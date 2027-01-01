use serde_json::Value;

use crate::types::{ModelTokenUsage, TokenUsage};

impl ModelTokenUsage {
    /// Returns `true` if all counters are zero.
    pub const fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cache_read_tokens == 0
            && self.cache_write_tokens == 0
            && self.total_tokens == 0
    }

    /// Accumulates `other` into `self` using saturating arithmetic.
    pub fn add_assign(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }

    fn normalized_total(
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        explicit_total: Option<u64>,
    ) -> u64 {
        let sum = input
            .saturating_add(output)
            .saturating_add(cache_read)
            .saturating_add(cache_write);
        match explicit_total {
            Some(total) if total > 0 || sum == 0 => total,
            _ => sum,
        }
    }
}

impl TokenUsage {
    /// Returns `true` if no token counts have been recorded.
    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cache_read_tokens == 0
            && self.cache_write_tokens == 0
            && self.total_tokens == 0
            && self.by_model.is_empty()
    }

    /// Adds a usage sample, optionally attributing it to `model`.
    pub fn add_sample(
        &mut self,
        model: Option<&str>,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        explicit_total: Option<u64>,
    ) {
        let total_tokens = ModelTokenUsage::normalized_total(
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            explicit_total,
        );
        let sample = ModelTokenUsage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            total_tokens,
        };
        if sample.is_empty() {
            return;
        }

        self.input_tokens = self.input_tokens.saturating_add(sample.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(sample.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(sample.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(sample.cache_write_tokens);
        self.total_tokens = self.total_tokens.saturating_add(sample.total_tokens);

        if let Some(model_name) = model.map(str::trim).filter(|m| !m.is_empty()) {
            self.by_model
                .entry(model_name.to_string())
                .or_default()
                .add_assign(sample);
        }
    }

    /// Merges another `TokenUsage` into `self` (totals and per-model breakdown).
    pub fn merge(&mut self, other: &Self) {
        if other.is_empty() {
            return;
        }
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);

        for (model, model_usage) in &other.by_model {
            self.by_model
                .entry(model.clone())
                .or_default()
                .add_assign(*model_usage);
        }
    }

    /// Parses an ACP usage JSON object into a `TokenUsage`.
    ///
    /// Supports both `camelCase` and `snake_case` field conventions used across ACP agents.
    pub fn from_acp_value(value: &Value, fallback_model: Option<&str>) -> Option<Self> {
        let obj = value.as_object()?;
        let mut usage = Self::default();

        if let Some(by_model) = obj
            .get("byModel")
            .or_else(|| obj.get("by_model"))
            .and_then(Value::as_object)
        {
            for (model_name, entry) in by_model {
                if let Some(sample) = parse_model_usage(entry) {
                    usage.add_sample(
                        Some(model_name.as_str()),
                        sample.input_tokens,
                        sample.output_tokens,
                        sample.cache_read_tokens,
                        sample.cache_write_tokens,
                        Some(sample.total_tokens),
                    );
                }
            }
            if !usage.is_empty() {
                return Some(usage);
            }
        }

        let sample = parse_model_usage(value)?;
        let model = obj
            .get("model")
            .or_else(|| obj.get("modelId"))
            .or_else(|| obj.get("model_id"))
            .and_then(Value::as_str)
            .or(fallback_model);

        usage.add_sample(
            model,
            sample.input_tokens,
            sample.output_tokens,
            sample.cache_read_tokens,
            sample.cache_write_tokens,
            Some(sample.total_tokens),
        );

        (!usage.is_empty()).then_some(usage)
    }
}

fn parse_model_usage(value: &Value) -> Option<ModelTokenUsage> {
    let obj = value.as_object()?;
    let input = get_u64(
        obj,
        &[
            "inputTokens",
            "input_tokens",
            "promptTokens",
            "prompt_tokens",
        ],
    );
    let output = get_u64(
        obj,
        &[
            "outputTokens",
            "output_tokens",
            "completionTokens",
            "completion_tokens",
        ],
    );
    let cache_read = get_u64(
        obj,
        &[
            "cacheReadTokens",
            "cache_read_tokens",
            "cacheReadInputTokens",
            "cache_read_input_tokens",
            "cachedInputTokens",
            "cached_input_tokens",
        ],
    );
    let cache_write = get_u64(
        obj,
        &[
            "cacheWriteTokens",
            "cache_write_tokens",
            "cacheCreationInputTokens",
            "cache_creation_input_tokens",
        ],
    );
    let explicit_total = get_u64(obj, &["totalTokens", "total_tokens"]);

    if input.is_none()
        && output.is_none()
        && cache_read.is_none()
        && cache_write.is_none()
        && explicit_total.is_none()
    {
        return None;
    }

    let input_tokens = input.unwrap_or(0);
    let output_tokens = output.unwrap_or(0);
    let cache_read_tokens = cache_read.unwrap_or(0);
    let cache_write_tokens = cache_write.unwrap_or(0);
    let total_tokens = ModelTokenUsage::normalized_total(
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        explicit_total,
    );

    Some(ModelTokenUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        total_tokens,
    })
}

fn get_u64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulates_totals_and_per_model_breakdown() {
        let mut total = TokenUsage::default();
        total.add_sample(Some("model-a"), 100, 40, 20, 10, None);
        total.add_sample(Some("model-a"), 50, 10, 0, 0, None);
        total.add_sample(Some("model-b"), 200, 80, 0, 0, Some(280));

        assert_eq!(total.input_tokens, 350);
        assert_eq!(total.output_tokens, 130);
        assert_eq!(total.cache_read_tokens, 20);
        assert_eq!(total.cache_write_tokens, 10);
        assert_eq!(total.total_tokens, 510);

        let a = total.by_model.get("model-a").unwrap();
        assert_eq!(a.input_tokens, 150);
        assert_eq!(a.output_tokens, 50);
        assert_eq!(a.total_tokens, 230);

        let b = total.by_model.get("model-b").unwrap();
        assert_eq!(b.total_tokens, 280);
    }

    #[test]
    fn parses_snake_and_camel_case_acp_usage_payloads() {
        let v1 = serde_json::json!({
            "inputTokens": 120,
            "outputTokens": 30,
            "cacheReadInputTokens": 40,
            "model": "test-model"
        });
        let u1 = TokenUsage::from_acp_value(&v1, None).unwrap();
        assert_eq!(u1.input_tokens, 120);
        assert_eq!(u1.output_tokens, 30);
        assert_eq!(u1.cache_read_tokens, 40);
        assert_eq!(u1.total_tokens, 190);
        assert!(u1.by_model.contains_key("test-model"));

        let v2 = serde_json::json!({
            "prompt_tokens": 10,
            "completion_tokens": 5
        });
        let u2 = TokenUsage::from_acp_value(&v2, Some("fallback-m")).unwrap();
        assert_eq!(u2.total_tokens, 15);
        assert!(u2.by_model.contains_key("fallback-m"));
    }
}
