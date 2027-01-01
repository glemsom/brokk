//! Token estimation for the context budget and shared meter math.

use std::sync::OnceLock;

use crate::provider::ChatMessage;

/// A before/after context-estimate pair with derived savings.
///
/// Keeping the pair together prevents callers from passing a `saved` value
/// that disagrees with the two estimates it is derived from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenDelta {
    pub before: usize,
    pub after: usize,
}

impl TokenDelta {
    pub fn new(before: usize, after: usize) -> Self {
        Self { before, after }
    }

    pub fn saved(self) -> usize {
        self.before.saturating_sub(self.after)
    }
}

/// Token estimate for one string, using `tiktoken-rs` (o200k).
///
/// The tokenizer is built once and cached. If it cannot be built (which should
/// not happen in practice because the data is embedded), a conservative
/// bytes/4 estimate is used instead.
pub fn estimate_text_tokens(text: &str) -> usize {
    static BPE: OnceLock<Option<tiktoken_rs::CoreBPE>> = OnceLock::new();
    match BPE.get_or_init(|| tiktoken_rs::o200k_base().ok()) {
        Some(bpe) => bpe.encode_ordinary(text).len(),
        None => text.len().div_ceil(4),
    }
}

pub fn estimate_messages_tokens(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .map(|message| {
            let mut tokens = estimate_text_tokens(&message.content) + 4;
            for call in &message.tool_calls {
                tokens += estimate_text_tokens(&call.name);
                tokens += estimate_text_tokens(&call.arguments);
                tokens += 4;
            }
            tokens
        })
        .sum()
}

/// Conservative bounds for the provider-calibration multiplier.
pub const MIN_CALIBRATION_FACTOR: f64 = 0.5;
pub const MAX_CALIBRATION_FACTOR: f64 = 2.0;

/// Minimum reported and estimated tokens for a usage sample to be usable.
pub const MIN_CALIBRATION_SAMPLE_TOKENS: usize = 1_000;

/// Multiplier converting the local unanchored tokenizer estimate into the
/// active provider/model's reported token scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenCalibration {
    factor: f64,
}

impl Default for TokenCalibration {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl TokenCalibration {
    pub const IDENTITY: Self = Self { factor: 1.0 };

    pub fn from_factor(factor: f64) -> Self {
        if !factor.is_finite() || factor <= 0.0 {
            return Self::IDENTITY;
        }
        Self {
            factor: factor.clamp(MIN_CALIBRATION_FACTOR, MAX_CALIBRATION_FACTOR),
        }
    }

    /// Derives a calibration from provider-reported usage and the raw
    /// unanchored estimate for the same request history. Tiny samples are
    /// rejected so per-request overhead noise cannot move policy thresholds.
    pub fn from_usage(reported_tokens: u64, estimated_tokens: usize) -> Option<Self> {
        let reported = usize::try_from(reported_tokens).ok()?;
        if reported < MIN_CALIBRATION_SAMPLE_TOKENS
            || estimated_tokens < MIN_CALIBRATION_SAMPLE_TOKENS
        {
            return None;
        }
        Some(Self::from_factor(reported as f64 / estimated_tokens as f64))
    }

    pub fn factor(self) -> f64 {
        self.factor
    }

    pub fn scale_tokens(self, tokens: usize) -> usize {
        if self.factor == 1.0 {
            return tokens;
        }
        ((tokens as f64) * self.factor).round() as usize
    }

    pub fn text_tokens(self, text: &str) -> usize {
        self.scale_tokens(estimate_text_tokens(text))
    }

    pub fn messages_tokens(self, messages: &[ChatMessage]) -> usize {
        self.scale_tokens(estimate_messages_tokens(messages))
    }
}

pub const COMPACTION_RESERVE_TOKENS: usize = 16_000;

pub fn context_threshold(context_window: usize) -> usize {
    ((context_window as f64) * 0.90) as usize
}

pub fn compaction_eligible(context_window: usize) -> bool {
    context_window > COMPACTION_RESERVE_TOKENS
}

/// Estimate threshold at which last-resort compaction is attempted.
///
/// For large windows this is the smaller of the ~90% stop threshold and the
/// reserve threshold (`window - 16K`). Ineligible windows keep the stop
/// threshold and never compact.
pub fn compaction_threshold(context_window: usize) -> usize {
    if compaction_eligible(context_window) {
        context_window
            .saturating_sub(COMPACTION_RESERVE_TOKENS)
            .min(context_threshold(context_window))
    } else {
        context_threshold(context_window)
    }
}

/// Percentage of the context window in use, clamped to 0–100.
pub fn context_percent(used: usize, window: usize) -> usize {
    if window == 0 {
        return 100;
    }
    let percent = used.saturating_mul(100) / window;
    percent.min(100)
}

/// Unclamped percentage of the context window in use.
pub fn context_percent_f64(used: usize, window: usize) -> f64 {
    if window == 0 {
        return 0.0;
    }
    (used as f64 / window as f64) * 100.0
}

/// Context window fraction, clamped to `0.0..=1.0`.
pub fn context_fraction(used: usize, window: usize) -> f64 {
    if window == 0 {
        return 0.0;
    }
    (used as f64 / window as f64).clamp(0.0, 1.0)
}

/// One measured context size, in estimated tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextSize(usize);

impl ContextSize {
    pub fn measure(history: &[ChatMessage], system: &str, base: Option<(u64, usize)>) -> Self {
        Self::measure_with_calibration(history, system, base, TokenCalibration::IDENTITY)
    }

    pub fn measure_with_calibration(
        history: &[ChatMessage],
        system: &str,
        base: Option<(u64, usize)>,
        calibration: TokenCalibration,
    ) -> Self {
        Self(context_estimate(history, system, base, calibration))
    }

    pub fn tokens(self) -> usize {
        self.0
    }

    /// Tokens saved relative to `before` (the receiver is the after measurement).
    pub fn saved_since(self, before: Self) -> usize {
        before.0.saturating_sub(self.0)
    }
}

/// Estimates the context size for the next provider call.
///
/// With an API usage base, the reported total (input + output) is authoritative
/// and only messages added since are calibrated-estimated. Without one, the
/// system prompt and the whole history are estimated through the calibration.
fn context_estimate(
    history: &[ChatMessage],
    system: &str,
    base: Option<(u64, usize)>,
    calibration: TokenCalibration,
) -> usize {
    match base {
        Some((tokens, index)) if index <= history.len() => {
            tokens as usize + calibration.messages_tokens(&history[index..])
        }
        _ => calibration.text_tokens(system) + calibration.messages_tokens(history),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Role;

    #[test]
    fn token_estimates_are_sane() {
        assert_eq!(estimate_text_tokens(""), 0);
        let short = estimate_text_tokens("hello");
        let long = estimate_text_tokens(&"hello ".repeat(100));
        assert!(short > 0);
        assert!(long > short * 10, "long={long} short={short}");

        let message = ChatMessage::text(Role::User, "hello");
        assert!(estimate_messages_tokens(&[message]) > estimate_text_tokens("hello"));
    }

    #[test]
    fn context_estimate_uses_the_usage_base_when_present() {
        let empty: Vec<ChatMessage> = Vec::new();
        assert_eq!(
            ContextSize::measure(&empty, "", None).tokens(),
            0,
            "no messages and no system prompt is zero"
        );
        assert!(ContextSize::measure(&empty, "You are Brokk.", None).tokens() > 0);
        assert_eq!(
            ContextSize::measure(&empty, "ignored", Some((1234, 0))).tokens(),
            1234,
            "usage base is authoritative when nothing was added"
        );
        assert!(
            ContextSize::measure(
                &[ChatMessage::text(Role::User, "hello")],
                "ignored",
                Some((1234, 0))
            )
            .tokens()
                > 1234
        );

        let history = vec![
            ChatMessage::text(Role::User, "old"),
            ChatMessage::text(Role::Assistant, "old reply"),
            ChatMessage::text(Role::User, "new"),
        ];
        let expected = 5_000 + estimate_messages_tokens(&history[2..]);
        assert_eq!(
            ContextSize::measure(&history, "ignored", Some((5_000, 2))).tokens(),
            expected
        );
    }

    #[test]
    fn calibration_defaults_to_identity_and_clamps_samples() {
        assert_eq!(TokenCalibration::default(), TokenCalibration::IDENTITY);
        assert_eq!(TokenCalibration::IDENTITY.factor(), 1.0);
        assert_eq!(TokenCalibration::from_factor(f64::NAN).factor(), 1.0);
        assert_eq!(TokenCalibration::from_factor(0.0).factor(), 1.0);
        assert_eq!(TokenCalibration::from_factor(-1.0).factor(), 1.0);
        assert_eq!(TokenCalibration::from_factor(10.0).factor(), 2.0);
        assert_eq!(TokenCalibration::from_factor(0.01).factor(), 0.5);

        assert_eq!(TokenCalibration::from_usage(999, 5_000), None);
        assert_eq!(TokenCalibration::from_usage(5_000, 999), None);
        assert_eq!(
            TokenCalibration::from_usage(10_000, 2_000)
                .unwrap()
                .factor(),
            2.0
        );
        assert_eq!(
            TokenCalibration::from_usage(1_000, 100_000)
                .unwrap()
                .factor(),
            0.5
        );
    }

    #[test]
    fn calibration_scales_unanchored_estimates_and_keeps_the_base_authoritative() {
        let history = vec![ChatMessage::text(Role::User, "hello ".repeat(1_000))];
        let system = "You are Brokk, a careful coding agent.";
        let raw = ContextSize::measure(&history, system, None).tokens();
        assert!(raw >= MIN_CALIBRATION_SAMPLE_TOKENS, "raw={raw}");

        let calibration = TokenCalibration::from_usage((raw * 2) as u64, raw).unwrap();
        assert_eq!(calibration.factor(), 2.0);
        assert_eq!(
            ContextSize::measure_with_calibration(&history, system, None, calibration).tokens(),
            raw * 2
        );

        let mut with_added = history.clone();
        with_added.push(ChatMessage::text(Role::User, "new message"));
        let added = &with_added[history.len()..];
        let expected = 1_234 + calibration.messages_tokens(added);
        assert_eq!(
            ContextSize::measure_with_calibration(
                &with_added,
                "ignored",
                Some((1_234, history.len())),
                calibration
            )
            .tokens(),
            expected
        );
        assert_eq!(
            ContextSize::measure_with_calibration(
                &history,
                "ignored",
                Some((1_234, 1)),
                calibration
            )
            .tokens(),
            1_234,
            "an exact usage anchor is unaffected by calibration"
        );
    }

    #[test]
    fn context_size_measures_and_reports_savings() {
        let before_history = vec![ChatMessage::text(Role::User, "old context text")];
        let after_history = vec![ChatMessage::text(Role::User, "small")];
        let before = ContextSize::measure(&before_history, "system", None);
        let after = ContextSize::measure(&after_history, "system", None);
        assert_eq!(
            before.tokens(),
            ContextSize::measure(&before_history, "system", None).tokens()
        );
        assert_eq!(after.saved_since(before), before.tokens() - after.tokens());
        assert_eq!(before.saved_since(before), 0);
        assert_eq!(ContextSize::default().saved_since(before), before.tokens());
        assert_eq!(
            before.saved_since(ContextSize::default()),
            0,
            "savings saturate when the after measurement is larger"
        );
        assert_eq!(
            ContextSize::measure(&[], "ignored", Some((1234, 0))).tokens(),
            1234
        );
    }

    #[test]
    fn thresholds_match_the_stop_and_reserve_policy() {
        assert_eq!(context_threshold(200_000), 180_000);
        assert_eq!(context_threshold(40_000), 36_000);
        assert_eq!(context_threshold(10), 9);
        assert_eq!(context_threshold(0), 0);

        assert!(!compaction_eligible(COMPACTION_RESERVE_TOKENS));
        assert!(compaction_eligible(COMPACTION_RESERVE_TOKENS + 1));

        assert_eq!(compaction_threshold(200_000), 180_000);
        assert_eq!(compaction_threshold(40_000), 24_000);
        assert_eq!(compaction_threshold(16_000), context_threshold(16_000));
        assert_eq!(compaction_threshold(10), 9);
    }

    #[test]
    fn percentages_share_clamping_and_zero_window_rules() {
        assert_eq!(context_percent(0, 100), 0);
        assert_eq!(context_percent(25, 200), 12);
        assert_eq!(context_percent(500, 100), 100);
        assert_eq!(context_percent(0, 0), 100);

        assert_eq!(context_percent_f64(25_000, 200_000), 12.5);
        assert_eq!(context_percent_f64(300_000, 200_000), 150.0);
        assert_eq!(context_percent_f64(10, 0), 0.0);

        assert_eq!(context_fraction(25_000, 200_000), 0.125);
        assert_eq!(context_fraction(300_000, 200_000), 1.0);
        assert_eq!(context_fraction(10, 0), 0.0);
    }
}
