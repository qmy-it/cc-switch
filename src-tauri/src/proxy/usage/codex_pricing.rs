//! Codex API estimates shared by proxy requests, session imports and missing-price backfills.
//! https://developers.openai.com/api/docs/models/gpt-6.3-astra
//! https://openai.com/api-fast-mode/

use super::calculator::ModelPricing;
use rust_decimal::Decimal;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpeedTier {
    Standard,
    Fast,
    Ultrafast,
}

impl SpeedTier {
    pub(crate) fn from_settings(settings: &Value) -> Option<Self> {
        Some(match settings.get("service_tier")?.as_str() {
            Some("priority" | "fast") => Self::Fast,
            Some("ultrafast") => Self::Ultrafast,
            _ => Self::Standard,
        })
    }

    pub(crate) fn session_multiplier(self, model: &str, created_at: i64) -> Decimal {
        match self {
            Self::Standard => Decimal::ONE,
            Self::Fast => multiplier(model, true),
            Self::Ultrafast => {
                // GPT-6.2 promotion ends at 2027-03-01 00:00 Pacific (08:00 UTC).
                // https://developers.openai.com/api/docs/models/gpt-6.2-sol
                const PROMO_END: i64 = 1_803_888_000;
                match crate::services::usage_stats::codex_pricing_model(model).as_str() {
                    "gpt-6.2-sol" | "gpt-6.2-astra" if created_at < PROMO_END => Decimal::from(3),
                    "gpt-6.2-sol" | "gpt-6.2-astra" | "gpt-6.1-sol" | "gpt-6-astra" => {
                        Decimal::from(6)
                    }
                    _ => Decimal::ONE,
                }
            }
        }
    }
}

pub(crate) fn fast_tier(settings: &Value) -> Option<bool> {
    SpeedTier::from_settings(settings).map(|tier| tier == SpeedTier::Fast)
}

/// `thread_settings_applied` carries a complete `ThreadSettingsSnapshot`, which
/// skips `service_tier` once it is cleared: a missing tier means Standard here,
/// unlike a partial `turn_context`, where it means "unchanged".
pub(crate) fn snapshot_tier(thread_settings: &Value) -> SpeedTier {
    SpeedTier::from_settings(thread_settings).unwrap_or(SpeedTier::Standard)
}

pub(crate) fn response_tier(value: &Value) -> Option<bool> {
    // An absent/null response tier gives us no evidence of a server override.
    let reported = |v: &Value| {
        v.get("service_tier")?
            .as_str()
            .filter(|tier| !tier.is_empty())
            .map(|tier| matches!(tier, "priority" | "fast"))
    };
    value
        .get("response")
        .and_then(reported)
        .or_else(|| reported(value))
}

pub(crate) fn stream_fast(events: &[Value], requested_fast: bool) -> bool {
    events
        .iter()
        .rev()
        .find_map(response_tier)
        .unwrap_or(requested_fast)
}

pub(crate) fn proxy_multiplier(app: &str, model: &str, fast: bool, provider: Decimal) -> Decimal {
    if app == "codex" {
        provider * multiplier(model, fast)
    } else {
        provider
    }
}

pub(crate) fn supports_tiers(model: &str) -> bool {
    let normalized = crate::services::usage_stats::codex_pricing_model(model);
    matches!(
        normalized.as_str(),
        "gpt-6.3-astra"
            | "gpt-6.2-astra"
            | "gpt-6.2-sol"
            | "gpt-6.1-sol"
            | "gpt-6.1-terra"
            | "gpt-6-astra"
            | "gpt-6-sol"
            | "gpt-6-luna"
    )
}

pub(crate) fn multiplier(model: &str, fast: bool) -> Decimal {
    if fast && supports_tiers(model) {
        Decimal::TWO
    } else {
        Decimal::ONE
    }
}

pub(crate) const LONG_CONTEXT_THRESHOLD: u32 = 272_000;

// The threshold includes cache reads and writes, and applies to the entire request.
// Change a per-request copy, never the cached base rates. Fast stacks on top.
pub(crate) fn adjust_context(price: &mut ModelPricing, app: &str, model: &str, input: u32) {
    if app == "codex" && input > LONG_CONTEXT_THRESHOLD && supports_tiers(model) {
        price.input_cost_per_million *= Decimal::TWO;
        price.output_cost_per_million *= Decimal::new(15, 1);
        price.cache_read_cost_per_million *= Decimal::TWO;
        price.cache_creation_cost_per_million *= Decimal::TWO;
    }
}

/// The Codex surcharges applied to a request, stored as `pricing_tier`.
/// Same conditions as [`multiplier`] and [`adjust_context`]: comma-separated
/// `fast` / `long_context`, or None when the request is billed at standard rates.
pub(crate) fn pricing_tier(app: &str, model: &str, fast: bool, input: u32) -> Option<&'static str> {
    if app != "codex" || !supports_tiers(model) {
        return None;
    }
    match (fast, input > LONG_CONTEXT_THRESHOLD) {
        (true, true) => Some("fast,long_context"),
        (true, false) => Some("fast"),
        (false, true) => Some("long_context"),
        (false, false) => None,
    }
}

// Session multipliers contain only the speed surcharge. Proxy rates can also
// include a provider multiplier, so they must use the reported tier instead.
pub(crate) fn session_pricing_tier(
    model: &str,
    multiplier: Decimal,
    input: u32,
) -> Option<&'static str> {
    let ultra = multiplier == Decimal::from(3) || multiplier == Decimal::from(6);
    if ultra && supports_tiers(model) {
        return Some(if input > LONG_CONTEXT_THRESHOLD {
            "ultrafast,long_context"
        } else {
            "ultrafast"
        });
    }
    pricing_tier("codex", model, multiplier == Decimal::TWO, input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn last_reported_tier_wins_and_null_is_unknown() {
        let mut events = vec![json!({"response":{"service_tier":"priority"}})];
        assert!(stream_fast(&events, false));
        events.push(json!({"response":{"service_tier":"default"}}));
        assert!(!stream_fast(&events, true));
        assert!(stream_fast(&[json!({"service_tier":null})], true));
        assert_eq!(response_tier(&json!({"service_tier":"fast"})), Some(true));
    }

    #[test]
    fn pricing_tier_names_the_surcharges_that_apply() {
        let over = LONG_CONTEXT_THRESHOLD + 1;
        assert_eq!(
            pricing_tier("codex", "gpt-6.3-astra", true, 10),
            Some("fast")
        );
        assert_eq!(
            pricing_tier("codex", "gpt-6.3-astra", false, over),
            Some("long_context")
        );
        assert_eq!(
            pricing_tier("codex", "gpt-6.3-astra", true, over),
            Some("fast,long_context")
        );
        assert_eq!(
            pricing_tier("codex", "gpt-6.3-astra", false, LONG_CONTEXT_THRESHOLD),
            None
        );
        assert_eq!(pricing_tier("codex", "gpt-5.5", true, over), None);
        assert_eq!(pricing_tier("claude", "gpt-6.3-astra", true, over), None);
    }

    #[test]
    fn fast_stacks_with_provider_only_for_supported_codex_models() {
        let provider = Decimal::new(75, 2);
        for model in [
            "gpt-6.3-astra",
            "OpenAI/GPT-6.1-SOL@HIGH",
            "gpt-6.2-astra-2026-07-01",
        ] {
            assert_eq!(
                proxy_multiplier("codex", model, true, provider),
                Decimal::new(15, 1)
            );
            assert_eq!(proxy_multiplier("codex", model, false, provider), provider);
            assert_eq!(proxy_multiplier("claude", model, true, provider), provider);
        }
        assert_eq!(
            proxy_multiplier("codex", "gpt-6.3-astra-custom", true, provider),
            provider
        );
    }
}
