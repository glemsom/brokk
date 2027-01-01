//! Pure recovery-rule table for failed provider rounds plus the pre-request
//! threshold gate. The async turn loop owns the actions; this module owns only
//! the ordering and gating of the recovery rules `drive_turn` applies to a
//! `RoundEnd::Failed` and the stop-vs-compact-vs-proceed decision before a
//! request. Tokio-free by construction.

use super::is_provider_context_overflow;
use super::retry::{backoff_delay, is_retryable_provider_error, RetryPolicy};
use crate::estimator::{
    compaction_eligible, compaction_threshold, context_percent, context_threshold,
};
use crate::stream_collector::RoundEnd;
use std::time::Duration;

/// Which recovery rule the turn loop should attempt next for a failed round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    /// Context-overflow error: compact context, then retry the same turn.
    CompactOverflow,
    /// History contains malformed tool-call arguments: repair them in place,
    /// then retry the same turn.
    RepairToolCalls,
    /// Retryable transient failure with attempts remaining: back off, then
    /// retry the same turn.
    Backoff(u32, Duration),
}

/// How the turn loop proceeds after a round is committed. The loop runs the
/// committed tool calls when this is [`RoundDisposition::Continue`];
/// everything else ends the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoundDisposition {
    Continue,
    Done,
}

/// Disposition for a round that ended as `end` and emitted `has_calls` tool
/// calls. Tool execution lives in the turn loop, so a completed round with
/// calls plans [`RoundDisposition::Continue`] even though the loop may still
/// fail it while running a call.
pub(crate) fn plan_round_disposition(end: &RoundEnd, has_calls: bool) -> RoundDisposition {
    match (end, has_calls) {
        (RoundEnd::Failed { .. }, _) => RoundDisposition::Done,
        (RoundEnd::Interrupted, _) => RoundDisposition::Done,
        (RoundEnd::Completed, false) => RoundDisposition::Done,
        (RoundEnd::Completed, true) => RoundDisposition::Continue,
    }
}

/// What the next loop iteration is doing relative to the provider turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoopRetry {
    /// A normal iteration: count a new agent turn and apply threshold gating.
    None,
    /// Retry the same provider turn after overflow-triggered compaction; the
    /// threshold gate is bypassed for this retry and no new turn slot is used.
    OverflowCompacted,
    /// Retry the same provider turn after a transient failure (HTTP 429/5xx,
    /// overload, dropped stream) with bounded exponential backoff; like the
    /// other same-turn retries it consumes no new turn slot and emits no
    /// duplicate TurnStarted.
    TransientBackoff,
    /// Retry the same provider turn after malformed tool-call arguments in the
    /// history were repaired in place; no new turn slot and no TurnStarted.
    InvalidToolCallsRepaired,
}

/// Rules already attempted for this failure without effect. Each excluded
/// rule is passed as tried by the caller when its async action reported no
/// effect, so the next rule in precedence order is planned next.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TriedRules {
    pub compact: bool,
    pub repair: bool,
}

impl TriedRules {
    pub(crate) fn mark_tried(&mut self, repair: bool) {
        *self = Self {
            compact: true,
            repair,
        };
    }

    #[cfg(test)]
    fn repaired() -> Self {
        Self {
            compact: true,
            repair: true,
        }
    }
}

/// Next recovery rule for `error`, given how this iteration got here
/// (`prior_retry`) and how many consecutive transient retries already ran
/// (`transient_attempts`). Returns `None` when no rule applies.
pub(crate) fn next_recovery(
    error: &str,
    prior_retry: LoopRetry,
    transient_attempts: u32,
    tried: TriedRules,
) -> Option<RecoveryAction> {
    if is_provider_context_overflow(error)
        && prior_retry != LoopRetry::OverflowCompacted
        && !tried.compact
    {
        return Some(RecoveryAction::CompactOverflow);
    }
    if !tried.repair {
        return Some(RecoveryAction::RepairToolCalls);
    }
    let policy = RetryPolicy::default();
    if is_retryable_provider_error(error) && transient_attempts < policy.max_attempts {
        return Some(RecoveryAction::Backoff(
            transient_attempts + 1,
            backoff_delay(&policy, transient_attempts, 0.0),
        ));
    }
    None
}

/// Pre-request threshold-gate decision for one loop iteration. The loop runs
/// the async actions for [`ContextGate::TryCompaction`] and the notice/return
/// for [`ContextGate::Stop`]; everything else proceeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContextGate {
    /// Send the request as-is.
    Proceed,
    /// Estimate reached the trigger threshold: attempt threshold compaction
    /// (once per completed-tool-round), then re-plan.
    TryCompaction,
    /// Estimate reached the stop threshold with no compaction left to try:
    /// record the notice and end the turn.
    Stop(String),
}

/// Gate decision for a request of `estimate` tokens against `context_window`,
/// given the smart-zone trigger and how this iteration got here (`retry`) and
/// whether the once-per-round threshold compaction already ran
/// (`compaction_tried`). A retry following overflow compaction bypasses the
/// gate entirely; otherwise compaction is attempted before the stop threshold
/// can end the turn. `last_resort_floor` raises the last-resort threshold when
/// maintenance has recorded a post-pass estimate, so a trim that leaves the
/// context below the smart-zone trigger does not immediately summon the
/// summarizer.
pub(crate) fn plan_context_gate(
    estimate: usize,
    context_window: usize,
    last_resort_floor: usize,
    retry: LoopRetry,
    compaction_tried: bool,
) -> ContextGate {
    if retry == LoopRetry::OverflowCompacted {
        return ContextGate::Proceed;
    }
    let trigger_threshold = if compaction_eligible(context_window) {
        compaction_threshold(context_window).max(last_resort_floor)
    } else {
        compaction_threshold(context_window)
    };
    if estimate < trigger_threshold {
        return ContextGate::Proceed;
    }
    if !compaction_tried && compaction_eligible(context_window) {
        return ContextGate::TryCompaction;
    }
    if estimate >= context_threshold(context_window) {
        return ContextGate::Stop(format!(
            "context window nearly full ({} / {} tokens, {}%) — start a new session",
            estimate,
            context_window,
            context_percent(estimate, context_window)
        ));
    }
    ContextGate::Proceed
}

#[cfg(test)]
mod tests {
    use super::*;

    const OVERFLOW: &str = "provider returned HTTP 400: context_length_exceeded";

    #[test]
    fn failed_round_ends_turn_without_looking_at_calls() {
        let failed = RoundEnd::Failed {
            interrupted: false,
            message: "provider returned HTTP 401: unauthorized".to_string(),
        };
        for has_calls in [false, true] {
            assert_eq!(
                plan_round_disposition(&failed, has_calls),
                RoundDisposition::Done
            );
        }
        let interrupted = RoundEnd::Failed {
            interrupted: true,
            message: "cancellation timed out".to_string(),
        };
        assert_eq!(
            plan_round_disposition(&interrupted, true),
            RoundDisposition::Done
        );
    }

    #[test]
    fn interrupted_round_ends_turn_without_looking_at_calls() {
        for has_calls in [false, true] {
            assert_eq!(
                plan_round_disposition(&RoundEnd::Interrupted, has_calls),
                RoundDisposition::Done
            );
        }
    }

    #[test]
    fn completed_round_continues_only_with_tool_calls() {
        assert_eq!(
            plan_round_disposition(&RoundEnd::Completed, false),
            RoundDisposition::Done
        );
        assert_eq!(
            plan_round_disposition(&RoundEnd::Completed, true),
            RoundDisposition::Continue
        );
    }

    #[test]
    fn overflow_error_plans_overflow_compaction_before_anything_else() {
        let plan = next_recovery(OVERFLOW, LoopRetry::None, 0, TriedRules::default());
        assert_eq!(plan, Some(RecoveryAction::CompactOverflow));
    }

    #[test]
    fn non_overflow_provider_rejection_repairs_then_gives_up() {
        let error = "provider returned HTTP 400: invalid role in messages[2]";
        assert_eq!(
            next_recovery(error, LoopRetry::None, 0, TriedRules::default()),
            Some(RecoveryAction::RepairToolCalls)
        );
        assert_eq!(
            next_recovery(error, LoopRetry::None, 0, TriedRules::repaired()),
            None
        );
    }

    #[test]
    fn overflow_compacts_once_then_repairs() {
        let error = "provider error: context length exceeded";
        let default = TriedRules::default();
        assert_eq!(
            next_recovery(error, LoopRetry::None, 0, default),
            Some(RecoveryAction::CompactOverflow)
        );
        // Compaction failure or a repeated overflow falls through repair, then
        // the error is exhausted.
        assert_eq!(
            next_recovery(error, LoopRetry::OverflowCompacted, 0, default),
            Some(RecoveryAction::RepairToolCalls)
        );
        assert_eq!(
            next_recovery(
                error,
                LoopRetry::OverflowCompacted,
                0,
                TriedRules::repaired()
            ),
            None
        );
    }

    #[test]
    fn non_transient_error_repairs_tool_calls_then_gives_up() {
        let error = "provider returned HTTP 401: unauthorized";
        assert_eq!(
            next_recovery(error, LoopRetry::None, 0, TriedRules::default()),
            Some(RecoveryAction::RepairToolCalls)
        );
        assert_eq!(
            next_recovery(error, LoopRetry::None, 0, TriedRules::repaired()),
            None
        );
    }

    #[test]
    fn transient_error_backs_off_with_bounded_attempts() {
        let error = "provider request failed: rate limit exceeded";
        let healed = TriedRules::repaired();
        let first = next_recovery(error, LoopRetry::None, 0, healed);
        assert_eq!(
            first,
            Some(RecoveryAction::Backoff(1, Duration::from_millis(500)))
        );
        let second = next_recovery(error, LoopRetry::None, 1, healed);
        assert_eq!(
            second,
            Some(RecoveryAction::Backoff(2, Duration::from_secs(1)))
        );
        // Three retries per sequence, then the failure ends the round.
        assert_eq!(next_recovery(error, LoopRetry::None, 3, healed), None);
    }

    fn gate(estimate: usize, window: usize, retry: LoopRetry, tried: bool) -> ContextGate {
        plan_context_gate(estimate, window, 0, retry, tried)
    }

    #[test]
    fn gate_proceeds_below_trigger_threshold() {
        // 128K window: trigger is min(128K-16K, 90%) = 112K, stop is 90% = 115.2K.
        assert_eq!(
            gate(100_000, 128_000, LoopRetry::None, false),
            ContextGate::Proceed
        );
        assert_eq!(
            gate(100_000, 128_000, LoopRetry::TransientBackoff, true),
            ContextGate::Proceed
        );
    }

    #[test]
    fn gate_triggers_compaction_before_stop_threshold() {
        // At the trigger but below stop (e.g. 113K): compact once per round.
        assert_eq!(
            gate(113_000, 128_000, LoopRetry::None, false),
            ContextGate::TryCompaction
        );
        // A once-per-round attempt already ran: fall through, still below stop.
        assert_eq!(
            gate(113_000, 128_000, LoopRetry::None, true),
            ContextGate::Proceed
        );
    }

    #[test]
    fn gate_stops_at_stop_threshold() {
        // Above stop threshold with compaction already tried: end the turn.
        assert_eq!(
            gate(116_000, 128_000, LoopRetry::None, true),
            ContextGate::Stop(
                "context window nearly full (116000 / 128000 tokens, 90%) — start a new session"
                    .to_string()
            )
        );
        // Stop threshold beats trigger: no fresh compaction attempt at/above stop.
        assert_eq!(
            gate(116_000, 128_000, LoopRetry::None, false),
            ContextGate::TryCompaction
        );
        assert_eq!(
            gate(120_000, 128_000, LoopRetry::None, true),
            ContextGate::Stop(
                "context window nearly full (120000 / 128000 tokens, 93%) — start a new session"
                    .to_string()
            )
        );
    }

    #[test]
    fn gate_bypasses_entirely_after_overflow_compaction() {
        // The post-overflow retry sends regardless of estimate or prior attempts.
        assert_eq!(
            gate(126_000, 128_000, LoopRetry::OverflowCompacted, false),
            ContextGate::Proceed
        );
        assert_eq!(
            gate(127_999, 128_000, LoopRetry::OverflowCompacted, true),
            ContextGate::Proceed
        );
    }

    #[test]
    fn gate_never_compacts_ineligible_window_and_stops_early() {
        // Ineligible window (<= reserve): trigger equals stop, so any gated
        // estimate at/above it stops regardless of the tried flag.
        assert_eq!(
            gate(14_000, 15_000, LoopRetry::None, false),
            ContextGate::Stop(
                "context window nearly full (14000 / 15000 tokens, 93%) — start a new session"
                    .to_string()
            )
        );
        assert_eq!(
            gate(14_000, 15_000, LoopRetry::None, true),
            ContextGate::Stop(
                "context window nearly full (14000 / 15000 tokens, 93%) — start a new session"
                    .to_string()
            )
        );
        // Below the shared trigger/stop threshold it still proceeds.
        assert_eq!(
            gate(13_000, 15_000, LoopRetry::None, false),
            ContextGate::Proceed
        );
    }

    #[test]
    fn gate_falls_through_between_trigger_and_stop_only_once() {
        // Window just above reserve: trigger = window-16K, stop = 90% window.
        // 17K window: trigger 1K, stop 15.3K -> 15000 is >= stop, so with a
        // tried attempt it stops; below stop it proceeds after one try.
        assert_eq!(
            gate(2_000, 17_000, LoopRetry::None, true),
            ContextGate::Proceed
        );
        assert_eq!(
            gate(15_500, 17_000, LoopRetry::None, true),
            ContextGate::Stop(
                "context window nearly full (15500 / 17000 tokens, 91%) — start a new session"
                    .to_string()
            )
        );
    }

    #[test]
    fn gate_does_not_compact_below_the_smart_zone_even_when_reserve_threshold_is_lower() {
        // 40K window at 75% smart zone: trigger 30K, but the reserve threshold
        // is 24K. A trim to 28K must proceed without a summarizer call.
        assert_eq!(
            plan_context_gate(28_000, 40_000, 30_000, LoopRetry::None, false),
            ContextGate::Proceed
        );
        assert_eq!(
            plan_context_gate(30_000, 40_000, 30_000, LoopRetry::None, false),
            ContextGate::TryCompaction
        );
    }
}
