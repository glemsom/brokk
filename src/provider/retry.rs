//! Transient-failure classifier and bounded exponential-backoff policy for
//! same-turn provider retries. Pure (no tokio); the caller supplies the
//! already-random jitter so the delay math stays unit-testable.

use std::time::Duration;

use super::{is_provider_context_overflow, is_provider_context_rejection};

/// Conservative classifier for transient provider failures worth retrying.
///
/// Matches only transient HTTP statuses, overload/rate-limit wording, and
/// stream/transport failures. Context-overflow and context-rejection errors
/// have their own retry paths and never match, and ordinary 4xx client errors
/// do not match.
pub fn is_retryable_provider_error(message: &str) -> bool {
    if is_provider_context_overflow(message) || is_provider_context_rejection(message) {
        return false;
    }
    let lower = message.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "http 429",
        "http 500",
        "http 502",
        "http 503",
        "http 504",
        "http 529",
        "rate limit",
        "too many requests",
        "overloaded",
        "server error",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "timed out",
        "connection reset",
        "connection closed",
        "broken pipe",
        "stream ended unexpectedly",
        "provider stream error",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Bounded retry policy for one transient-failure sequence within a round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Maximum retries per consecutive transient-failure sequence.
    pub max_attempts: u32,
    /// Base delay for the first retry (doubles per attempt).
    pub base: Duration,
    /// Upper bound on the un-jittered delay.
    pub max: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base: Duration::from_millis(500),
            max: Duration::from_secs(8),
        }
    }
}

/// Exponential backoff with caller-supplied jitter. `attempt` is 0-based
/// (0 => first retry); `jitter` is an already-drawn value in `[0.0, 1.0]`,
/// scaled by `1.0 - jitter / 2.0` so the delay stays within `[0.5, 1.0]` of
/// `clamp(base * 2^attempt, max)` and never drops below 1ms.
pub fn backoff_delay(policy: &RetryPolicy, attempt: u32, jitter: f64) -> Duration {
    let factor = 1.0 - jitter / 2.0;
    let micros = clamp(base_times_two_pow(policy.base, attempt), policy.max)
        .as_micros()
        .saturating_mul(((factor * 1e6).round() as u64) as u128)
        / 1_000_000;
    // 1ms floor, expressed in microseconds.
    Duration::from_micros(micros.max(1_000) as u64)
}

fn base_times_two_pow(base: Duration, attempt: u32) -> Duration {
    // Shift as an integer count of microseconds so even large attempt counts
    // saturate cleanly at `policy.max` instead of overflowing a float.
    let micros = base.as_micros().saturating_mul(1u128 << attempt.min(127));
    Duration::from_micros(micros as u64)
}

fn clamp(delay: Duration, max: Duration) -> Duration {
    if delay > max {
        max
    } else {
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_transient_failures() {
        for message in [
            "provider returned HTTP 429 Too Many Requests",
            "provider returned HTTP 500: internal",
            "provider returned HTTP 502: bad gateway",
            "provider returned HTTP 503: service unavailable",
            "provider returned HTTP 504: gateway timeout",
            "provider returned HTTP 529: overloaded",
            "provider request failed: rate limit exceeded",
            "provider stream ended unexpectedly",
            "provider stream error: connection reset by peer",
            "provider request failed: broken pipe",
            "connection closed before completion",
            "request TIMED OUT after 30s",
        ] {
            assert!(is_retryable_provider_error(message), "{message}");
        }
    }

    #[test]
    fn overflow_and_rejection_and_client_errors_are_not_retryable() {
        for message in [
            "provider returned HTTP 400: this model's maximum context length is 8192 tokens",
            "provider returned HTTP 400: context_length_exceeded",
            "provider error: invalid role in messages[0]",
            "provider returned HTTP 400: bad request",
            "provider returned HTTP 401: unauthorized",
            "provider returned HTTP 403: forbidden",
            "provider returned HTTP 404: model not found",
            "",
        ] {
            assert!(!is_retryable_provider_error(message), "{message}");
        }
    }

    #[test]
    fn backoff_grows_monotonically_and_clamps_at_max() {
        let policy = RetryPolicy::default();
        let first = backoff_delay(&policy, 0, 0.0);
        let second = backoff_delay(&policy, 1, 0.0);
        let third = backoff_delay(&policy, 2, 0.0);
        assert_eq!(first, Duration::from_millis(500));
        assert_eq!(second, Duration::from_secs(1));
        assert_eq!(third, Duration::from_secs(2));
        // base * 2^128 would overflow; the clamp keeps it at max.
        assert_eq!(backoff_delay(&policy, 200, 0.0), Duration::from_secs(8));
        // Jitter only ever shrinks a delay, never past the clamp's ceiling.
        assert!(backoff_delay(&policy, 200, 1.0) <= Duration::from_secs(8));
    }

    #[test]
    fn backoff_jitter_stays_within_half_to_full_and_attempt_zero_is_base() {
        let policy = RetryPolicy::default();
        let base = Duration::from_millis(500);
        assert_eq!(backoff_delay(&policy, 0, 0.0), base);
        for jitter in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let delay = backoff_delay(&policy, 1, jitter);
            assert!(delay >= base * 2 / 2, "jitter {jitter}: {delay:?}");
            assert!(delay <= base * 2, "jitter {jitter}: {delay:?}");
        }
    }

    #[test]
    fn backoff_floor_is_one_millisecond() {
        let policy = RetryPolicy {
            base: Duration::ZERO,
            max: Duration::from_secs(1),
            ..RetryPolicy::default()
        };
        assert_eq!(backoff_delay(&policy, 0, 0.0), Duration::from_millis(1));
    }
}
