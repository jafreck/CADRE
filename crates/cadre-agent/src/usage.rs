//! Normalized token-usage counter extraction, multi-turn accumulation, and reconciliation.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::types::{ModelTokenCounts, TokenUsage, UsageStatus};

/// Raw counter evidence gathered from one or more provider usage payloads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageEvidence {
    /// Inclusive total input tokens (`fresh_input + cache_read + cache_write`).
    pub input: Option<u64>,
    /// Uncached input tokens when reported distinctly.
    pub fresh_input: Option<u64>,
    /// Output / completion tokens.
    pub output: Option<u64>,
    /// Prompt-cache read tokens (subset of `input`).
    pub cache_read: Option<u64>,
    /// Prompt-cache write tokens (subset of `input`).
    pub cache_write: Option<u64>,
    /// Reasoning / thinking tokens.
    pub thought: Option<u64>,
    /// True if any counter overflowed, was malformed, or violated invariants.
    pub suspect: bool,
}

const FRESH_INPUT_KEYS: &[&str] = &["freshInput", "fresh_input"];
const INPUT_KEYS: &[&str] = &[
    "input",
    "inputTokens",
    "input_tokens",
    "promptTokens",
    "prompt_tokens",
    "tokensIn",
    "tokens_in",
];
const OUTPUT_KEYS: &[&str] = &[
    "output",
    "outputTokens",
    "output_tokens",
    "completionTokens",
    "completion_tokens",
    "tokensOut",
    "tokens_out",
];
const CACHE_READ_KEYS: &[&str] = &[
    "cacheRead",
    "cachedReadTokens",
    "cached_read_tokens",
    "cachedInput",
    "cachedInputTokens",
    "cached_input_tokens",
    "cacheReadTokens",
    "cacheReadInputTokens",
    "cache_read_tokens",
    "cache_read_input_tokens",
    "cache_read",
    "tokensCached",
    "tokens_cached",
];
const CACHE_WRITE_KEYS: &[&str] = &[
    "cacheWrite",
    "cachedWriteTokens",
    "cached_write_tokens",
    "cacheWriteInput",
    "cacheWriteTokens",
    "cacheCreationInputTokens",
    "cache_write_tokens",
    "cache_creation_input_tokens",
    "cache_write",
];
const THOUGHT_KEYS: &[&str] = &[
    "thought",
    "thoughtTokens",
    "thought_tokens",
    "thinkingTokens",
    "thinking_tokens",
    "reasoningTokens",
    "reasoning_tokens",
    "reasoning",
];

fn checked_add(a: u64, b: u64, suspect: &mut bool) -> u64 {
    if let Some(sum) = a.checked_add(b) {
        sum
    } else {
        *suspect = true;
        u64::MAX
    }
}

fn read_u64_field(
    obj: &serde_json::Map<String, Value>,
    keys: &[&str],
    suspect: &mut bool,
) -> Option<u64> {
    for key in keys {
        if let Some(val) = obj.get(*key) {
            if let Some(n) = val.as_u64() {
                return Some(n);
            }
            if val.is_null() {
                continue;
            }
            *suspect = true;
        }
    }
    None
}

/// Extract token counter evidence from a JSON object.
///
/// When `fresh_input_mode` is `true` (e.g. Anthropic/Claude payloads where `input_tokens`
/// excludes cached read/write tokens), `input_tokens` is recorded as `fresh_input` and
/// `input` becomes `fresh_input + cache_read + cache_write`.
pub fn read_counters(value: &Value, fresh_input_mode: bool) -> UsageEvidence {
    let mut ev = UsageEvidence::default();
    let Some(obj) = value.as_object() else {
        return ev;
    };

    ev.fresh_input = read_u64_field(obj, FRESH_INPUT_KEYS, &mut ev.suspect);
    ev.input = read_u64_field(obj, INPUT_KEYS, &mut ev.suspect);
    ev.output = read_u64_field(obj, OUTPUT_KEYS, &mut ev.suspect);
    ev.cache_read = read_u64_field(obj, CACHE_READ_KEYS, &mut ev.suspect);
    ev.cache_write = read_u64_field(obj, CACHE_WRITE_KEYS, &mut ev.suspect);
    ev.thought = read_u64_field(obj, THOUGHT_KEYS, &mut ev.suspect);

    if fresh_input_mode && let Some(raw_input) = ev.input {
        ev.fresh_input = Some(raw_input);
        let with_read = checked_add(raw_input, ev.cache_read.unwrap_or(0), &mut ev.suspect);
        ev.input = Some(checked_add(
            with_read,
            ev.cache_write.unwrap_or(0),
            &mut ev.suspect,
        ));
    }

    ev
}

impl UsageEvidence {
    /// Returns `true` if at least one counter field was observed.
    pub const fn has_counters(&self) -> bool {
        self.input.is_some()
            || self.fresh_input.is_some()
            || self.output.is_some()
            || self.cache_read.is_some()
            || self.cache_write.is_some()
            || self.thought.is_some()
    }

    /// Returns `true` if both `input` and `output` are present and not suspect.
    pub const fn is_complete(&self) -> bool {
        !self.suspect && self.input.is_some() && self.output.is_some()
    }

    /// Element-wise maximum across two evidence observations.
    #[must_use]
    pub fn maximum(&self, other: &Self) -> Self {
        let max_opt = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.max(y)),
            (Some(x), None) => Some(x),
            (None, Some(y)) => Some(y),
            (None, None) => None,
        };
        Self {
            input: max_opt(self.input, other.input),
            fresh_input: max_opt(self.fresh_input, other.fresh_input),
            output: max_opt(self.output, other.output),
            cache_read: max_opt(self.cache_read, other.cache_read),
            cache_write: max_opt(self.cache_write, other.cache_write),
            thought: max_opt(self.thought, other.thought),
            suspect: self.suspect || other.suspect,
        }
    }

    /// Accumulate `part` into `self` (used across multiple turns).
    pub fn accumulate(&mut self, part: &Self) {
        let add_opt = |dst: &mut Option<u64>, src: Option<u64>, suspect: &mut bool| {
            if let Some(v) = src {
                *dst = Some(checked_add(dst.unwrap_or(0), v, suspect));
            }
        };
        add_opt(&mut self.input, part.input, &mut self.suspect);
        add_opt(&mut self.fresh_input, part.fresh_input, &mut self.suspect);
        add_opt(&mut self.output, part.output, &mut self.suspect);
        add_opt(&mut self.cache_read, part.cache_read, &mut self.suspect);
        add_opt(&mut self.cache_write, part.cache_write, &mut self.suspect);
        add_opt(&mut self.thought, part.thought, &mut self.suspect);
        if part.suspect {
            self.suspect = true;
        }
    }

    /// Ensure `input >= fresh_input + cache_read + cache_write`.
    pub fn include_cache_bounds(&mut self) {
        let cached = checked_add(
            self.cache_read.unwrap_or(0),
            self.cache_write.unwrap_or(0),
            &mut self.suspect,
        );
        let floor = checked_add(self.fresh_input.unwrap_or(0), cached, &mut self.suspect);
        self.input = Some(self.input.unwrap_or(0).max(floor));
    }

    /// Normalize into [`ModelTokenCounts`], clamping cache counts to `input`.
    pub fn normalized_counts(&mut self) -> ModelTokenCounts {
        let read = self.cache_read.unwrap_or(0);
        let write = self.cache_write.unwrap_or(0);
        let input = self
            .input
            .unwrap_or_else(|| checked_add(read, write, &mut self.suspect));
        if read > input || write > input.saturating_sub(read) {
            self.suspect = true;
        }
        let cache_read = input.min(read);
        let cache_write = (input - cache_read).min(write);
        ModelTokenCounts {
            input,
            output: self.output.unwrap_or(0),
            cache_read: (cache_read > 0).then_some(cache_read),
            cache_write: (cache_write > 0).then_some(cache_write),
            thought: self.thought.filter(|&v| v > 0),
        }
    }
}

/// Read an aggregate payload whose `input` represents fresh uncached input
/// (supplemented by per-model cached counts when the aggregate omits them).
pub fn read_fresh_aggregate(
    value: Option<&Value>,
    models: &BTreeMap<String, UsageEvidence>,
    observed_fresh: bool,
) -> UsageEvidence {
    let Some(val) = value else {
        return UsageEvidence::default();
    };
    let mut raw = read_counters(val, false);
    if raw.input.is_some() || raw.cache_read.is_some() || raw.cache_write.is_some() {
        let mut observed = UsageEvidence::default();
        for row in models.values() {
            observed.accumulate(&UsageEvidence {
                fresh_input: if observed_fresh {
                    row.fresh_input
                } else {
                    None
                },
                cache_read: row.cache_read,
                cache_write: row.cache_write,
                ..UsageEvidence::default()
            });
        }
        if raw.input.is_none() {
            raw.suspect = true;
        }
        raw.fresh_input = raw.input.or(observed.fresh_input);
        let step1 = checked_add(
            raw.fresh_input.unwrap_or(0),
            raw.cache_read.or(observed.cache_read).unwrap_or(0),
            &mut raw.suspect,
        );
        raw.input = Some(checked_add(
            step1,
            raw.cache_write.or(observed.cache_write).unwrap_or(0),
            &mut raw.suspect,
        ));
        if observed.suspect {
            raw.suspect = true;
        }
    }
    raw
}

fn any_field_less(a: &UsageEvidence, b: &UsageEvidence) -> bool {
    let check = |av: Option<u64>, bv: Option<u64>| av.is_some_and(|x| x < bv.unwrap_or(0));
    check(a.input, b.input)
        || check(a.fresh_input, b.fresh_input)
        || check(a.output, b.output)
        || check(a.cache_read, b.cache_read)
        || check(a.cache_write, b.cache_write)
        || check(a.thought, b.thought)
}

fn any_field_greater(a: &UsageEvidence, b: &UsageEvidence) -> bool {
    let check = |av: Option<u64>, bv: Option<u64>| av.is_some_and(|x| x > bv.unwrap_or(0));
    check(a.input, b.input)
        || check(a.fresh_input, b.fresh_input)
        || check(a.output, b.output)
        || check(a.cache_read, b.cache_read)
        || check(a.cache_write, b.cache_write)
        || check(a.thought, b.thought)
}

/// Build a normalized [`TokenUsage`] from an aggregate observation and optional
/// per-model breakdown.
#[allow(clippy::too_many_lines)]
pub fn build_token_usage(
    aggregate: &UsageEvidence,
    models: &BTreeMap<String, UsageEvidence>,
    model: impl Into<String>,
    observed_model: Option<String>,
    models_exhaustive: bool,
    partial: bool,
) -> Option<TokenUsage> {
    let mut rows = BTreeMap::<String, ModelTokenCounts>::new();
    let mut sum = UsageEvidence::default();
    let mut all_models_complete = models_exhaustive && !models.is_empty();

    for (name, ev) in models {
        if ev.has_counters() {
            let mut ev_copy = ev.clone();
            let row = ev_copy.normalized_counts();
            sum.accumulate(&UsageEvidence {
                input: Some(row.input),
                fresh_input: ev.fresh_input,
                output: Some(row.output),
                cache_read: row.cache_read,
                cache_write: row.cache_write,
                thought: ev.thought,
                suspect: ev_copy.suspect,
            });
            rows.insert(name.clone(), row);
        }
        all_models_complete = all_models_complete && ev.is_complete();
    }

    if !aggregate.has_counters() && rows.is_empty() {
        return None;
    }

    let mut combined = sum.maximum(aggregate);
    if aggregate.input.is_none() || combined.fresh_input.is_some() {
        combined.include_cache_bounds();
    }
    let total = combined.normalized_counts();

    let below_model_bounds = any_field_less(aggregate, &combined);
    let unexplained_totals = any_field_greater(aggregate, &sum);

    let status = if !partial
        && !combined.suspect
        && !below_model_bounds
        && (aggregate.is_complete() || (all_models_complete && !unexplained_totals))
    {
        UsageStatus::Complete
    } else {
        UsageStatus::Partial
    };

    let sum_input = sum.input.unwrap_or(0);
    let sum_output = sum.output.unwrap_or(0);
    let sum_read = sum.cache_read.unwrap_or(0);
    let sum_write = sum.cache_write.unwrap_or(0);

    let residual_input = total.input.checked_sub(sum_input);
    let residual_output = total.output.checked_sub(sum_output);
    let residual_read = total.cache_read.unwrap_or(0).checked_sub(sum_read);
    let residual_write = total.cache_write.unwrap_or(0).checked_sub(sum_write);

    let balances = !sum.suspect
        && residual_input.is_some()
        && residual_output.is_some()
        && residual_read.is_some()
        && residual_write.is_some()
        && residual_input
            .unwrap()
            .saturating_sub(residual_read.unwrap())
            >= residual_write.unwrap();

    if balances && !rows.is_empty() && (residual_input.unwrap() > 0 || residual_output.unwrap() > 0)
    {
        let mut unknown = rows
            .get("unknown")
            .map(|r| UsageEvidence {
                input: Some(r.input),
                output: Some(r.output),
                cache_read: r.cache_read,
                cache_write: r.cache_write,
                thought: r.thought,
                ..UsageEvidence::default()
            })
            .unwrap_or_default();
        unknown.accumulate(&UsageEvidence {
            input: residual_input,
            output: residual_output,
            cache_read: residual_read,
            cache_write: residual_write,
            ..UsageEvidence::default()
        });
        rows.insert("unknown".to_owned(), unknown.normalized_counts());
    }

    let max_fresh = total
        .input
        .saturating_sub(total.cache_read.unwrap_or(0))
        .saturating_sub(total.cache_write.unwrap_or(0));
    let fresh_input = combined.fresh_input.filter(|&f| f <= max_fresh);

    let by_model =
        if balances && (rows.len() > 1 || (!rows.is_empty() && !rows.contains_key("unknown"))) {
            Some(rows)
        } else {
            None
        };

    Some(TokenUsage {
        input: total.input,
        fresh_input,
        output: total.output,
        cache_read: total.cache_read,
        cache_write: total.cache_write,
        thought: total.thought,
        total: total.input.saturating_add(total.output),
        model: model.into(),
        observed_model,
        by_model,
        cost_usd: None,
        status: Some(status),
        structured_only: true,
    })
}

/// Accumulate a per-turn [`TokenUsage`] into an existing multi-turn aggregate.
pub fn accumulate_turn_usage(existing: Option<TokenUsage>, turn: TokenUsage) -> TokenUsage {
    let Some(prev) = existing else {
        return turn;
    };

    let input = prev.input.saturating_add(turn.input);
    let output = prev.output.saturating_add(turn.output);
    let fresh_input = match (prev.fresh_input, turn.fresh_input) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let cache_read = match (prev.cache_read, turn.cache_read) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let cache_write = match (prev.cache_write, turn.cache_write) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let thought = match (prev.thought, turn.thought) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let cost_usd = match (prev.cost_usd, turn.cost_usd) {
        (Some(a), Some(b)) => Some(a + b),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let mut by_model = prev.by_model.unwrap_or_default();
    if let Some(turn_models) = turn.by_model {
        for (model_name, counts) in turn_models {
            let entry = by_model.entry(model_name).or_default();
            entry.input = entry.input.saturating_add(counts.input);
            entry.output = entry.output.saturating_add(counts.output);
            if let Some(cr) = counts.cache_read {
                entry.cache_read = Some(entry.cache_read.unwrap_or(0).saturating_add(cr));
            }
            if let Some(cw) = counts.cache_write {
                entry.cache_write = Some(entry.cache_write.unwrap_or(0).saturating_add(cw));
            }
            if let Some(th) = counts.thought {
                entry.thought = Some(entry.thought.unwrap_or(0).saturating_add(th));
            }
        }
    } else if turn.model != "unknown" && turn.model != "mixed" {
        let entry = by_model.entry(turn.model.clone()).or_default();
        entry.input = entry.input.saturating_add(turn.input);
        entry.output = entry.output.saturating_add(turn.output);
        if let Some(cr) = turn.cache_read {
            entry.cache_read = Some(entry.cache_read.unwrap_or(0).saturating_add(cr));
        }
        if let Some(cw) = turn.cache_write {
            entry.cache_write = Some(entry.cache_write.unwrap_or(0).saturating_add(cw));
        }
        if let Some(th) = turn.thought {
            entry.thought = Some(entry.thought.unwrap_or(0).saturating_add(th));
        }
    }

    let model = if by_model.len() > 1 {
        "mixed".to_owned()
    } else if prev.model == turn.model {
        prev.model
    } else if prev.model == "unknown" {
        turn.model
    } else if turn.model == "unknown" {
        prev.model
    } else {
        "mixed".to_owned()
    };

    let observed_model = turn.observed_model.or(prev.observed_model);
    let status = match (prev.status, turn.status) {
        (Some(UsageStatus::Complete), Some(UsageStatus::Complete)) => Some(UsageStatus::Complete),
        (Some(UsageStatus::Estimated), Some(UsageStatus::Estimated)) => {
            Some(UsageStatus::Estimated)
        }
        _ => Some(UsageStatus::Partial),
    };

    TokenUsage {
        input,
        fresh_input,
        output,
        cache_read,
        cache_write,
        thought,
        total: input.saturating_add(output),
        model,
        observed_model,
        by_model: (!by_model.is_empty()).then_some(by_model),
        cost_usd,
        status,
        structured_only: prev.structured_only && turn.structured_only,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_claude_fresh_input_counters() {
        let raw = json!({
            "input_tokens": 420,
            "cache_creation_input_tokens": 100,
            "cache_read_input_tokens": 800,
            "output_tokens": 95
        });
        let ev = read_counters(&raw, true);
        assert_eq!(ev.fresh_input, Some(420));
        assert_eq!(ev.input, Some(1_320));
        assert_eq!(ev.cache_read, Some(800));
        assert_eq!(ev.cache_write, Some(100));
        assert_eq!(ev.output, Some(95));
        assert!(ev.is_complete());
    }

    #[test]
    fn reads_acp_inclusive_usage_counters() {
        let raw = json!({
            "inputTokens": 510,
            "outputTokens": 32,
            "cachedReadTokens": 200,
            "cachedWriteTokens": 50,
            "thoughtTokens": 64,
            "totalTokens": 856
        });
        let ev = read_counters(&raw, false);
        let usage = build_token_usage(
            &ev,
            &BTreeMap::new(),
            "gemini-2.5-pro",
            Some("gemini-2.5-pro".into()),
            false,
            false,
        )
        .unwrap();
        assert_eq!(usage.input, 510);
        assert_eq!(usage.output, 32);
        assert_eq!(usage.cache_read, Some(200));
        assert_eq!(usage.cache_write, Some(50));
        assert_eq!(usage.thought, Some(64));
        assert_eq!(usage.total, 542);
        assert_eq!(usage.status, Some(UsageStatus::Complete));
    }

    #[test]
    fn accumulates_multi_turn_usage_across_models() {
        let mut by_m1 = BTreeMap::new();
        by_m1.insert(
            "claude-sonnet-4-6".to_owned(),
            ModelTokenCounts {
                input: 100,
                output: 20,
                cache_read: Some(40),
                cache_write: None,
                thought: None,
            },
        );
        let turn1 = TokenUsage {
            input: 100,
            output: 20,
            cache_read: Some(40),
            total: 120,
            model: "claude-sonnet-4-6".into(),
            observed_model: Some("claude-sonnet-4-6".into()),
            by_model: Some(by_m1),
            cost_usd: Some(0.01),
            status: Some(UsageStatus::Complete),
            structured_only: true,
            ..TokenUsage::default()
        };

        let mut by_m2 = BTreeMap::new();
        by_m2.insert(
            "claude-haiku-4-5".to_owned(),
            ModelTokenCounts {
                input: 50,
                output: 10,
                cache_read: None,
                cache_write: None,
                thought: Some(5),
            },
        );
        let turn2 = TokenUsage {
            input: 50,
            output: 10,
            thought: Some(5),
            total: 60,
            model: "claude-haiku-4-5".into(),
            observed_model: Some("claude-haiku-4-5".into()),
            by_model: Some(by_m2),
            cost_usd: Some(0.002),
            status: Some(UsageStatus::Complete),
            structured_only: true,
            ..TokenUsage::default()
        };

        let combined = accumulate_turn_usage(Some(turn1), turn2);
        assert_eq!(combined.input, 150);
        assert_eq!(combined.output, 30);
        assert_eq!(combined.cache_read, Some(40));
        assert_eq!(combined.thought, Some(5));
        assert_eq!(combined.total, 180);
        assert_eq!(combined.model, "mixed");
        assert!((combined.cost_usd.unwrap() - 0.012).abs() < 1e-9);
        assert_eq!(combined.by_model.as_ref().unwrap().len(), 2);
    }
}
