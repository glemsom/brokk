//! Optional per-model token price table and cost estimation.
//!
//! The prices below are approximate public list prices, NOT authoritative;
//! they back an estimated-cost display only and must never be presented as
//! billing data. Models with no entry show no cost anywhere.

use crate::provider::Usage;

/// Per-model list price in USD per 1,000,000 tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    pub input_per_mtok: f64,
    /// Discounted price for tokens served from the provider's prompt cache.
    pub cached_input_per_mtok: f64,
    pub output_per_mtok: f64,
}

/// Small table of approximate public list prices (see module docs). Model ids
/// match by case-insensitive substring; the first match wins, so put more
/// specific ids before the families they belong to.
pub const PRICES: &[(&str, ModelPricing)] = &[
    (
        "gpt-4o-mini",
        ModelPricing {
            input_per_mtok: 0.15,
            cached_input_per_mtok: 0.075,
            output_per_mtok: 0.60,
        },
    ),
    (
        "gpt-4o",
        ModelPricing {
            input_per_mtok: 2.50,
            cached_input_per_mtok: 1.25,
            output_per_mtok: 10.00,
        },
    ),
    (
        "o3",
        ModelPricing {
            input_per_mtok: 1.10,
            cached_input_per_mtok: 0.275,
            output_per_mtok: 4.40,
        },
    ),
    (
        "claude-opus",
        ModelPricing {
            input_per_mtok: 15.00,
            cached_input_per_mtok: 1.50,
            output_per_mtok: 75.00,
        },
    ),
    (
        "claude-3-5-sonnet",
        ModelPricing {
            input_per_mtok: 3.00,
            cached_input_per_mtok: 0.30,
            output_per_mtok: 15.00,
        },
    ),
    (
        "claude-sonnet",
        ModelPricing {
            input_per_mtok: 3.00,
            cached_input_per_mtok: 0.30,
            output_per_mtok: 15.00,
        },
    ),
];

/// Estimated cost in USD for one usage snapshot, or `None` when the model has
/// no known price (unknown pricing must never render as a fabricated $0.00).
///
/// The cached subset is priced at the discounted cache-read rate; any input
/// beyond it (including a `cached_tokens` that exceeds `input_tokens`) is
/// priced at the fresh input rate.
pub fn estimate_cost(model: &str, usage: &Usage) -> Option<f64> {
    let lower = model.to_ascii_lowercase();
    let pricing = PRICES
        .iter()
        .find(|(needle, _)| lower.contains(needle))
        .map(|(_, pricing)| pricing)?;
    let cached = usage.cached_tokens.unwrap_or(0).min(usage.input_tokens);
    let fresh = usage.input_tokens - cached;
    Some(
        fresh as f64 * pricing.input_per_mtok / 1e6
            + cached as f64 * pricing.cached_input_per_mtok / 1e6
            + usage.output_tokens as f64 * pricing.output_per_mtok / 1e6,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, output: u64, cached: Option<u64>) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
        }
    }

    #[test]
    fn known_model_returns_positive_cost() {
        let cost = estimate_cost("gpt-4o", &usage(1_000_000, 1_000_000, None)).unwrap();
        assert!((cost - 12.50).abs() < 1e-9, "{cost}");
        assert!(cost > 0.0);
    }

    #[test]
    fn unknown_model_has_no_cost() {
        assert_eq!(
            estimate_cost("mystery-model-x", &usage(100, 100, None)),
            None
        );
        assert_eq!(estimate_cost("", &usage(100, 100, Some(50))), None);
    }

    #[test]
    fn matching_is_case_insensitive_substring() {
        assert!(estimate_cost("openai/claude-sonnet-4", &usage(10, 10, None)).is_some());
        assert!(estimate_cost("GPT-4O", &usage(10, 10, None)).is_some());
    }

    #[test]
    fn cached_subset_is_priced_lower_than_fresh_input() {
        let full_fresh = estimate_cost("gpt-4o", &usage(1_000_000, 0, None)).unwrap();
        let with_cache = estimate_cost("gpt-4o", &usage(1_000_000, 0, Some(500_000))).unwrap();
        assert!(with_cache < full_fresh, "{with_cache} vs {full_fresh}");
    }

    #[test]
    fn cached_above_input_clamps_to_input() {
        // Fresh input clamps at zero: only the reported input tokens are
        // priced, entirely at the cached rate.
        let clamped = estimate_cost("gpt-4o", &usage(100, 0, Some(1_000))).unwrap();
        let all_cached = estimate_cost("gpt-4o", &usage(100, 0, Some(100))).unwrap();
        assert!(
            (clamped - all_cached).abs() < 1e-12,
            "{clamped} vs {all_cached}"
        );
        assert!(clamped < estimate_cost("gpt-4o", &usage(100, 0, None)).unwrap());
    }
}
