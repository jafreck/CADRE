//! Token cost estimator with prompt-cache discount awareness and fallback pricing.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::types::TokenUsage;

/// Per-unit token pricing (default unit: USD per 1,000 tokens).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPricing {
    /// Input token cost per pricing unit.
    pub input: f64,
    /// Output token cost per pricing unit.
    pub output: f64,
}

/// Pricing unit scale for [`CostEstimatorConfig`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PricingUnit {
    /// Prices specified per 1,000 tokens (default).
    #[default]
    Per1k,
    /// Prices specified per 1,000,000 tokens.
    Per1m,
}

/// Built-in default model pricing table (USD per 1,000 tokens), matching
/// CADRE's canonical pricing table.
pub const DEFAULT_MODEL_PRICING_ENTRIES: &[(&str, ModelPricing)] = &[
    (
        "gpt-4o",
        ModelPricing {
            input: 0.005,
            output: 0.015,
        },
    ),
    (
        "gpt-4o-mini",
        ModelPricing {
            input: 0.00015,
            output: 0.0006,
        },
    ),
    (
        "gpt-5",
        ModelPricing {
            input: 0.00125,
            output: 0.01,
        },
    ),
    (
        "gpt-5-mini",
        ModelPricing {
            input: 0.00025,
            output: 0.002,
        },
    ),
    (
        "gpt-5.1",
        ModelPricing {
            input: 0.00125,
            output: 0.01,
        },
    ),
    (
        "gpt-5.2",
        ModelPricing {
            input: 0.00175,
            output: 0.014,
        },
    ),
    (
        "gpt-5.3-codex",
        ModelPricing {
            input: 0.00175,
            output: 0.014,
        },
    ),
    (
        "gpt-5.4",
        ModelPricing {
            input: 0.0025,
            output: 0.015,
        },
    ),
    (
        "claude-sonnet-4",
        ModelPricing {
            input: 0.003,
            output: 0.015,
        },
    ),
    (
        "claude-sonnet-4.5",
        ModelPricing {
            input: 0.003,
            output: 0.015,
        },
    ),
    (
        "claude-sonnet-4-5",
        ModelPricing {
            input: 0.003,
            output: 0.015,
        },
    ),
    (
        "claude-sonnet-4.6",
        ModelPricing {
            input: 0.003,
            output: 0.015,
        },
    ),
    (
        "claude-sonnet-4-6",
        ModelPricing {
            input: 0.003,
            output: 0.015,
        },
    ),
    (
        "claude-opus-4",
        ModelPricing {
            input: 0.015,
            output: 0.075,
        },
    ),
    (
        "claude-opus-4.5",
        ModelPricing {
            input: 0.005,
            output: 0.025,
        },
    ),
    (
        "claude-opus-4-5",
        ModelPricing {
            input: 0.005,
            output: 0.025,
        },
    ),
    (
        "claude-opus-4.6",
        ModelPricing {
            input: 0.005,
            output: 0.025,
        },
    ),
    (
        "claude-opus-4-6",
        ModelPricing {
            input: 0.005,
            output: 0.025,
        },
    ),
    (
        "claude-haiku-4.5",
        ModelPricing {
            input: 0.001,
            output: 0.005,
        },
    ),
    (
        "claude-haiku-4-5",
        ModelPricing {
            input: 0.001,
            output: 0.005,
        },
    ),
    (
        "gemini-3-pro",
        ModelPricing {
            input: 0.002,
            output: 0.012,
        },
    ),
    (
        "gemini-3-flash",
        ModelPricing {
            input: 0.0005,
            output: 0.003,
        },
    ),
    (
        "gemini-3.5-pro",
        ModelPricing {
            input: 0.002,
            output: 0.012,
        },
    ),
    (
        "gemini-3.5-flash",
        ModelPricing {
            input: 0.0005,
            output: 0.003,
        },
    ),
    (
        "default",
        ModelPricing {
            input: 0.003,
            output: 0.015,
        },
    ),
];

/// Return a [`BTreeMap`] containing the built-in default pricing table (USD per 1k tokens).
pub fn default_model_pricing() -> BTreeMap<String, ModelPricing> {
    DEFAULT_MODEL_PRICING_ENTRIES
        .iter()
        .map(|(k, v)| ((*k).to_owned(), *v))
        .collect()
}

/// Optional callback invoked once per unrecognized model name.
pub type UnknownModelCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Configuration for [`CostEstimator`].
#[derive(Clone, Default)]
pub struct CostEstimatorConfig {
    /// Custom base pricing map (replaces built-in table when `Some`; `"default"` falls back to built-in).
    pub models: Option<BTreeMap<String, ModelPricing>>,
    /// Per-model pricing overrides applied on top of `models` / built-in defaults.
    pub cost_overrides: Option<BTreeMap<String, ModelPricing>>,
    /// Unit scale for `models` and `cost_overrides` (`Per1k` default, or `Per1m`).
    pub pricing_unit: PricingUnit,
    /// Discount applied to prompt-cache read tokens (`0.9` = 90% discount, default).
    pub cache_discount: Option<f64>,
    /// Cost multiplier applied to prompt-cache write tokens (`1.0` default).
    pub cache_write_multiplier: Option<f64>,
    /// Optional callback invoked once per unrecognized model name.
    pub on_unknown_model: Option<UnknownModelCallback>,
}

impl fmt::Debug for CostEstimatorConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CostEstimatorConfig")
            .field("models", &self.models)
            .field("cost_overrides", &self.cost_overrides)
            .field("pricing_unit", &self.pricing_unit)
            .field("cache_discount", &self.cache_discount)
            .field("cache_write_multiplier", &self.cache_write_multiplier)
            .field("has_on_unknown_model", &self.on_unknown_model.is_some())
            .finish()
    }
}

/// Detailed cost breakdown returned by [`CostEstimator::estimate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostEstimate {
    /// Total tokens (`input_tokens + output_tokens`).
    pub total_tokens: u64,
    /// Inclusive input tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Clamped cached input read tokens (present when `> 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    /// Clamped cached input write tokens (present when `> 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<u64>,
    /// Total input cost in USD.
    pub input_cost: f64,
    /// Total output cost in USD.
    pub output_cost: f64,
    /// Estimated USD saved from prompt-cache reads (present when `cached_input_tokens > 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_savings: Option<f64>,
    /// Combined `input_cost + output_cost` in USD.
    pub total_cost: f64,
    /// Model name used for this estimate (`"default"` when omitted).
    pub model: String,
}

const DEFAULT_FALLBACK_PRICING: ModelPricing = ModelPricing {
    input: 0.003,
    output: 0.015,
};

/// Prompt-cache-aware token cost estimator with fallback pricing.
pub struct CostEstimator {
    costs: BTreeMap<String, ModelPricing>,
    cache_discount: f64,
    cache_write_multiplier: f64,
    on_unknown_model: Option<UnknownModelCallback>,
    warned_models: Mutex<HashSet<String>>,
}

impl fmt::Debug for CostEstimator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CostEstimator")
            .field("model_count", &self.costs.len())
            .field("cache_discount", &self.cache_discount)
            .field("cache_write_multiplier", &self.cache_write_multiplier)
            .finish_non_exhaustive()
    }
}

impl Default for CostEstimator {
    fn default() -> Self {
        Self::new(CostEstimatorConfig::default())
    }
}

impl CostEstimator {
    /// Construct a new [`CostEstimator`] from `config`.
    pub fn new(config: CostEstimatorConfig) -> Self {
        let unit_scale = match config.pricing_unit {
            PricingUnit::Per1k => 1.0,
            PricingUnit::Per1m => 0.001,
        };

        let mut costs = if let Some(models) = config.models {
            let mut map = BTreeMap::new();
            for (model, pricing) in models {
                map.insert(
                    model,
                    ModelPricing {
                        input: pricing.input * unit_scale,
                        output: pricing.output * unit_scale,
                    },
                );
            }
            map.entry("default".to_owned())
                .or_insert(DEFAULT_FALLBACK_PRICING);
            map
        } else {
            default_model_pricing()
        };

        if let Some(overrides) = config.cost_overrides {
            for (model, pricing) in overrides {
                costs.insert(
                    model,
                    ModelPricing {
                        input: pricing.input * unit_scale,
                        output: pricing.output * unit_scale,
                    },
                );
            }
        }

        Self {
            costs,
            cache_discount: config.cache_discount.unwrap_or(0.9),
            cache_write_multiplier: config.cache_write_multiplier.unwrap_or(1.0),
            on_unknown_model: config.on_unknown_model,
            warned_models: Mutex::new(HashSet::new()),
        }
    }

    fn resolve_pricing(&self, model: Option<&str>) -> ModelPricing {
        let fallback = self
            .costs
            .get("default")
            .copied()
            .unwrap_or(DEFAULT_FALLBACK_PRICING);
        let Some(model_name) = model else {
            return fallback;
        };
        if model_name.is_empty() || model_name == "default" {
            return fallback;
        }
        if let Some(found) = self.costs.get(model_name) {
            return *found;
        }
        let mut warned = self
            .warned_models
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if warned.insert(model_name.to_owned()) {
            if let Some(ref cb) = self.on_unknown_model {
                cb(model_name);
            } else {
                tracing::debug!(
                    model = model_name,
                    "CostEstimator falling back to default pricing for unknown model"
                );
            }
        }
        fallback
    }

    /// Estimate USD cost from a normalized [`TokenUsage`].
    ///
    /// When `usage.by_model` is present with multiple models, estimates each model's
    /// slice accurately and sums the totals.
    pub fn estimate_usage(&self, usage: &TokenUsage) -> CostEstimate {
        if let Some(ref by_model) = usage.by_model
            && by_model.len() > 1
        {
            let mut input_cost = 0.0;
            let mut output_cost = 0.0;
            let mut cache_savings = 0.0;
            let mut any_cached = false;
            let mut cached_total = 0u64;
            let mut write_total = 0u64;

            for (model_name, counts) in by_model {
                let est = self.estimate(
                    counts.input,
                    counts.output,
                    Some(model_name.as_str()),
                    counts.cache_read.unwrap_or(0),
                    counts.cache_write.unwrap_or(0),
                );
                input_cost += est.input_cost;
                output_cost += est.output_cost;
                if let Some(saved) = est.cache_savings {
                    any_cached = true;
                    cache_savings += saved;
                }
                cached_total = cached_total.saturating_add(est.cached_input_tokens.unwrap_or(0));
                write_total = write_total.saturating_add(est.cache_write_input_tokens.unwrap_or(0));
            }

            return CostEstimate {
                total_tokens: usage.input.saturating_add(usage.output),
                input_tokens: usage.input,
                output_tokens: usage.output,
                cached_input_tokens: (cached_total > 0).then_some(cached_total),
                cache_write_input_tokens: (write_total > 0).then_some(write_total),
                input_cost,
                output_cost,
                cache_savings: any_cached.then_some(cache_savings),
                total_cost: input_cost + output_cost,
                model: usage.model.clone(),
            };
        }

        self.estimate(
            usage.input,
            usage.output,
            Some(usage.model.as_str()),
            usage.cache_read.unwrap_or(0),
            usage.cache_write.unwrap_or(0),
        )
    }

    /// Estimate USD cost from raw token counts.
    #[allow(clippy::cast_precision_loss)]
    pub fn estimate(
        &self,
        input_tokens: u64,
        output_tokens: u64,
        model: Option<&str>,
        cached_input_tokens: u64,
        cache_write_tokens: u64,
    ) -> CostEstimate {
        let pricing = self.resolve_pricing(model);
        let clamped_cached = cached_input_tokens.min(input_tokens);
        let remaining = input_tokens.saturating_sub(clamped_cached);
        let clamped_write = cache_write_tokens.min(remaining);
        let fresh = remaining.saturating_sub(clamped_write);

        let fresh_cost = (fresh as f64 / 1_000.0) * pricing.input;
        let cached_cost =
            (clamped_cached as f64 / 1_000.0) * pricing.input * (1.0 - self.cache_discount);
        let write_cost =
            (clamped_write as f64 / 1_000.0) * pricing.input * self.cache_write_multiplier;
        let input_cost = fresh_cost + cached_cost + write_cost;
        let output_cost = (output_tokens as f64 / 1_000.0) * pricing.output;
        let full_input_cost = (input_tokens as f64 / 1_000.0) * pricing.input;
        let cache_savings = (clamped_cached > 0).then_some(full_input_cost - input_cost);

        CostEstimate {
            total_tokens: input_tokens.saturating_add(output_tokens),
            input_tokens,
            output_tokens,
            cached_input_tokens: (clamped_cached > 0).then_some(clamped_cached),
            cache_write_input_tokens: (clamped_write > 0).then_some(clamped_write),
            input_cost,
            output_cost,
            cache_savings,
            total_cost: input_cost + output_cost,
            model: model.unwrap_or("default").to_owned(),
        }
    }

    /// Format a USD value with 4 decimal places (`$0.0123`).
    pub fn format_usd(cost: f64) -> String {
        format!("${cost:.4}")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn estimates_known_model_with_cache_discount() {
        let estimator = CostEstimator::default();
        let est = estimator.estimate(2_000, 1_000, Some("claude-sonnet-4-6"), 1_000, 0);
        // fresh: 1k * 0.003 = 0.003; cached: 1k * 0.003 * 0.1 = 0.0003; output: 1k * 0.015 = 0.015
        assert!((est.input_cost - 0.0033).abs() < 1e-9);
        assert!((est.output_cost - 0.015).abs() < 1e-9);
        assert!((est.total_cost - 0.0183).abs() < 1e-9);
        assert!((est.cache_savings.unwrap() - 0.0027).abs() < 1e-9);
        assert_eq!(CostEstimator::format_usd(est.total_cost), "$0.0183");
    }

    #[test]
    fn warns_once_for_unknown_model_and_falls_back_to_default() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let estimator = CostEstimator::new(CostEstimatorConfig {
            on_unknown_model: Some(Arc::new(move |_| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
            })),
            ..Default::default()
        });

        let a = estimator.estimate(1_000, 1_000, Some("mystery-model"), 0, 0);
        let b = estimator.estimate(1_000, 1_000, Some("mystery-model"), 0, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!((a.total_cost - 0.018).abs() < 1e-9);
        assert!((b.total_cost - 0.018).abs() < 1e-9);
    }

    #[test]
    fn supports_per_1m_unit_and_overrides() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "custom-fast".to_owned(),
            ModelPricing {
                input: 1.0,
                output: 4.0,
            },
        );
        let estimator = CostEstimator::new(CostEstimatorConfig {
            cost_overrides: Some(overrides),
            pricing_unit: PricingUnit::Per1m,
            ..Default::default()
        });
        let est = estimator.estimate(1_000_000, 500_000, Some("custom-fast"), 0, 0);
        assert!((est.input_cost - 1.0).abs() < 1e-9);
        assert!((est.output_cost - 2.0).abs() < 1e-9);
        assert!((est.total_cost - 3.0).abs() < 1e-9);
    }
}
