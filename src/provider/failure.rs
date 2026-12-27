//! Pure recovery-rule table for failed provider rounds. The async turn loop
//! owns the actions; this module owns only the ordering and gating of the
//! five recovery rules that `drive_turn` applies to a `RoundEnd::Failed`.
//! Tokio-free by construction.

use super::retry::{backoff_delay, is_retryable_provider_error, RetryPolicy};
use super::{is_provider_context_overflow, is_provider_context_rejection};
use std::time::Duration;

use crate::turn::LoopRetry;

/// Which recovery rule the turn loop should attempt next for a failed round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    /// Context-overflow error: compact context, then retry the same turn.
    CompactOverflow,
    /// Provider rejected the edited context: revert the pending edit, then
    /// retry the same turn.
    RevertEdit,
    /// History contains malformed tool-call arguments: repair them in place,
    /// then retry the same turn.
    RepairToolCalls,
    /// Retryable transient failure with attempts remaining: back off, then
    /// retry the same turn.
    Backoff(u32, Duration),
}

/// Rules already attempted for this failure without effect. Each excluded
/// rule is passed as tried by the caller when its async action reported no
/// effect, so the next rule in precedence order is planned next.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TriedRules {
    pub compact: bool,
    pub revert: bool,
    pub repair: bool,
}

impl TriedRules {
    #[cfg(test)]
    fn repaired() -> Self {
        Self {
            compact: true,
            revert: true,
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
    if is_provider_context_rejection(error) && !tried.revert {
        return Some(RecoveryAction::RevertEdit);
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

#[cfg(test)]
mod tests {
    use super::*;

    const OVERFLOW: &str = "provider returned HTTP 400: context_length_exceeded";

    #[test]
    fn overflow_error_plans_overflow_compaction_before_anything_else() {
        let plan = next_recovery(OVERFLOW, LoopRetry::None, 0, TriedRules::default());
        assert_eq!(plan, Some(RecoveryAction::CompactOverflow));
    }

    #[test]
    fn provider_rejection_plans_edit_revert() {
        let plan = next_recovery(
            "provider returned HTTP 400: invalid role in messages[2]",
            LoopRetry::None,
            0,
            TriedRules::default(),
        );
        assert_eq!(plan, Some(RecoveryAction::RevertEdit));
    }

    #[test]
    fn overflow_compacts_once_then_reverts_then_repairs() {
        let error = "provider error: context length exceeded";
        let default = TriedRules::default();
        assert_eq!(
            next_recovery(error, LoopRetry::None, 0, default),
            Some(RecoveryAction::CompactOverflow)
        );
        // Overflow never reverts (gated in the action); compaction failure
        // falls through repair, then the error is exhausted.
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
}
