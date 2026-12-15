//! Model-facing per-turn status meter formatting.

use std::time::Duration;

use crate::provider::Usage;

/// Prefix shared by every harness-generated context note.
pub const HARNESS_PREFIX: &str = "[harness]";

/// Cumulative provider-reported token usage for one runtime.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UsageTotals {
    /// Cumulative input tokens.
    pub input_tokens: u64,
    /// Cumulative cached input tokens (zero when absent).
    pub cached_input_tokens: u64,
    /// Cumulative output tokens.
    pub output_tokens: u64,
}

impl UsageTotals {
    /// Applies one provider round trip's usage snapshot.
    pub fn apply(&mut self, usage: &Usage) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(usage.cached_tokens.unwrap_or(0));
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
    }
}

/// Inputs to the single status-line formatter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeterSnapshot {
    /// Cumulative agent turn number (provider round trips in this runtime).
    pub turn: u32,
    /// Estimated token size of the next provider request.
    pub context_tokens: usize,
    /// Configured provider context window in tokens.
    pub context_window: usize,
    /// Cumulative provider-reported input tokens.
    pub input_tokens: u64,
    /// Cumulative provider-reported cached input tokens (zero when absent).
    pub cached_input_tokens: u64,
    /// Cumulative provider-reported output tokens.
    pub output_tokens: u64,
    /// Wall-clock time since runtime creation.
    pub elapsed: Duration,
}

/// Percentage of the context window in use, clamped to 0–100.
pub fn context_percent(used: usize, window: usize) -> usize {
    if window == 0 {
        return 100;
    }
    let percent = used.saturating_mul(100) / window;
    percent.min(100)
}

/// Formats the one-line harness status note.
pub fn format_status_line(snapshot: &MeterSnapshot) -> String {
    let minutes = snapshot.elapsed.as_secs_f64() / 60.0;
    format!(
        "{HARNESS_PREFIX} turn {} | context {}/{} tokens ({}%) | total in {} (cached {}) out {} | {:.1} min elapsed",
        snapshot.turn,
        group_thousands(snapshot.context_tokens as u64),
        group_thousands(snapshot.context_window as u64),
        context_percent(snapshot.context_tokens, snapshot.context_window),
        group_thousands(snapshot.input_tokens),
        group_thousands(snapshot.cached_input_tokens),
        group_thousands(snapshot.output_tokens),
        minutes,
    )
}

fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_the_sample_shape() {
        let snapshot = MeterSnapshot {
            turn: 4,
            context_tokens: 18_240,
            context_window: 200_000,
            input_tokens: 42_100,
            cached_input_tokens: 12_000,
            output_tokens: 3_820,
            elapsed: Duration::from_secs(144),
        };

        insta::assert_snapshot!(format_status_line(&snapshot));
    }

    #[test]
    fn formats_large_numbers_and_zero_cached() {
        let snapshot = MeterSnapshot {
            turn: 1_234,
            context_tokens: 1_234_567,
            context_window: 2_000_000,
            input_tokens: 9_876_543_210,
            cached_input_tokens: 0,
            output_tokens: 123_456_789,
            elapsed: Duration::from_secs(60 * 1_005 + 30),
        };

        insta::assert_snapshot!(format_status_line(&snapshot));
    }

    #[test]
    fn clamps_percentage_and_handles_minutes() {
        let over = MeterSnapshot {
            turn: 1,
            context_tokens: 500,
            context_window: 100,
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            elapsed: Duration::from_secs(0),
        };
        let line = format_status_line(&over);
        assert!(line.contains("context 500/100 tokens (100%)"), "{line}");
        assert!(line.ends_with("0.0 min elapsed"), "{line}");

        let zero = MeterSnapshot {
            context_tokens: 0,
            context_window: 100,
            ..over
        };
        assert!(
            format_status_line(&zero).contains("context 0/100 tokens (0%)"),
            "{}",
            format_status_line(&zero)
        );
    }
}
