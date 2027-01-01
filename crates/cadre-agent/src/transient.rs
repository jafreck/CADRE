//! Transient failure classification, `Retry-After` parsing, and plain-text usage fallback.

use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::types::{AgentErrorKind, TokenUsage, UsageStatus};

/// Structured failure detail extracted from protocol events or error responses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransientFailureDetail {
    /// Optional provider error type string (e.g. `"rate_limit_error"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
    /// Optional diagnostic message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Optional HTTP status code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    /// Optional extra key-value error data (e.g. `retryAfterMs`, `retryAfter`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Map<String, Value>>,
}

/// Output of [`classify_error_kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorClassification {
    /// Classified error category.
    pub kind: AgentErrorKind,
    /// Optional retry-after hint in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

static RETRY_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)retry[-_\s]?after(?:([-_\s]?ms))?[:=\s]+(\d+(?:\.\d+)?)\s*(ms|milliseconds?|s|sec|seconds?|m|min|minutes?|h|hr|hrs|hours?)?",
    )
    .expect("valid RETRY_AFTER_RE")
});

static HTTP_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)retry[-_\s]?after\s*[:=]\s*([A-Z][a-z]{2},\s+\d{1,2}\s+[A-Z][a-z]{2}\s+\d{4}\s+\d{2}:\d{2}:\d{2}\s+GMT)",
    )
    .expect("valid HTTP_DATE_RE")
});

static TRY_AGAIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:try again|retry|wait|available)\s+in\s+(?:about\s+|approximately\s+)?(\d+(?:\.\d+)?)\s*(ms|milliseconds?|s|sec|seconds?|m|min|minutes?|h|hr|hrs|hours?)",
    )
    .expect("valid TRY_AGAIN_RE")
});

static RATE_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b429\b|rate[\s_-]?limit|too many requests|quota exceeded|throttl")
        .expect("valid RATE_LIMIT_RE")
});

static AUTH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:401|403)\b|unauthorized|invalid api key|authentication failed|not logged in|expired token",
    )
    .expect("valid AUTH_RE")
});

static TRANSPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:502|503|504|529)\b|\bgoaway\b|failed to get response from the ai model|econnreset|econnrefused|etimedout|epipe|enotfound|eai_again|socket hang up|fetch failed|network error|connection (?:reset|refused|terminated|closed|error)|bad gateway|service (?:temporarily )?unavailable|gateway timeout|overloaded|transport",
    )
    .expect("valid TRANSPORT_RE")
});

static CLI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)no such agent:|error:\s*option|is invalid\.\s*allowed choices are|(?:unknown|unrecognized|unsupported)\s+(?:option|flag|argument)|unexpected argument",
    )
    .expect("valid CLI_RE")
});

static PLAIN_TEXT_TOKEN_RES: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        Regex::new(r"(?i)total[_\s]?tokens?[:\s]+(\d[\d,]*)").expect("valid token regex 1"),
        Regex::new(r"(?i)tokens?[_\s]?used[:\s]+(\d[\d,]*)").expect("valid token regex 2"),
        Regex::new(r"(?i)usage[:\s]+(\d[\d,]*)\s*tokens?").expect("valid token regex 3"),
    ]
});

fn is_transport_status(code: u16) -> bool {
    matches!(code, 500 | 502 | 503 | 504 | 520 | 522 | 524 | 529)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn round_positive_f64_to_u64(val: f64) -> Option<u64> {
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let rounded = val.round();
    if rounded <= 0.0 {
        return None;
    }
    if rounded >= u64::MAX as f64 {
        Some(u64::MAX)
    } else {
        Some(rounded as u64)
    }
}

fn convert_unit(value: f64, unit: Option<&str>, is_ms_key: bool) -> Option<u64> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let unit_lower = unit.map(str::to_ascii_lowercase);
    let ms = if is_ms_key
        || unit_lower
            .as_deref()
            .is_some_and(|u| u == "ms" || u.starts_with("millisecond"))
    {
        value
    } else if unit_lower
        .as_deref()
        .is_some_and(|u| u == "h" || u.starts_with("hr") || u.starts_with("hour"))
    {
        value * 3_600_000.0
    } else if unit_lower
        .as_deref()
        .is_some_and(|u| u == "m" || u.starts_with("min"))
    {
        value * 60_000.0
    } else {
        value * 1_000.0
    };
    round_positive_f64_to_u64(ms)
}

/// Parse a `Retry-After` or natural-language backoff duration hint from `text`,
/// using `now_ms` (Unix epoch milliseconds) as the reference clock for HTTP-dates.
pub fn parse_retry_after_ms_with_now(text: &str, now_ms: i64) -> Option<u64> {
    if let Some(caps) = RETRY_AFTER_RE.captures(text) {
        let is_ms_key = caps.get(1).is_some();
        if let Some(num_match) = caps.get(2)
            && let Ok(numeric) = num_match.as_str().parse::<f64>()
        {
            let unit = caps.get(3).map(|m| m.as_str());
            if let Some(ms) = convert_unit(numeric, unit, is_ms_key) {
                return Some(ms);
            }
        }
    }

    if let Some(caps) = HTTP_DATE_RE.captures(text)
        && let Some(date_str) = caps.get(1).map(|m| m.as_str())
        && let Ok(parsed) = DateTime::parse_from_rfc2822(date_str)
    {
        let delta = parsed.timestamp_millis() - now_ms;
        if delta > 0 {
            return u64::try_from(delta).ok();
        }
    }

    if let Some(caps) = TRY_AGAIN_RE.captures(text)
        && let Some(num_match) = caps.get(1)
        && let Ok(numeric) = num_match.as_str().parse::<f64>()
    {
        let unit = caps.get(2).map(|m| m.as_str());
        if let Some(ms) = convert_unit(numeric, unit, false) {
            return Some(ms);
        }
    }

    None
}

/// Parse a `Retry-After` hint from `text` using the current system clock.
pub fn parse_retry_after_ms(text: &str) -> Option<u64> {
    parse_retry_after_ms_with_now(text, Utc::now().timestamp_millis())
}

fn read_finite_f64(map: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(val) = map.get(*key).and_then(Value::as_f64)
            && val.is_finite()
        {
            return Some(val);
        }
    }
    None
}

/// Classify a failure into an [`AgentErrorKind`] and extract any `retry_after_ms` hint.
pub fn classify_error_kind(
    stderr: &str,
    details: &[TransientFailureDetail],
    extra_text: &str,
) -> ErrorClassification {
    let mut kind: Option<AgentErrorKind> = None;
    let mut retry_after_ms: Option<u64> = None;

    for err in details {
        if retry_after_ms.is_none()
            && let Some(ref data) = err.data
        {
            if let Some(ms_val) = read_finite_f64(data, &["retryAfterMs", "retry_after_ms"])
                && ms_val > 0.0
            {
                retry_after_ms = round_positive_f64_to_u64(ms_val);
            } else if let Some(sec_val) = read_finite_f64(data, &["retryAfter", "retry_after"])
                && sec_val > 0.0
            {
                retry_after_ms = round_positive_f64_to_u64(sec_val * 1_000.0);
            }
        }

        let mut parts = Vec::with_capacity(2);
        if let Some(ref et) = err.error_type
            && !et.is_empty()
        {
            parts.push(et.as_str());
        }
        if let Some(ref msg) = err.message
            && !msg.is_empty()
        {
            parts.push(msg.as_str());
        }
        let combined_err = parts.join(" ");

        if retry_after_ms.is_none() && !combined_err.is_empty() {
            retry_after_ms = parse_retry_after_ms(&combined_err);
        }

        if err.status_code == Some(429)
            || (!combined_err.is_empty() && RATE_LIMIT_RE.is_match(&combined_err))
        {
            kind = Some(AgentErrorKind::RateLimit);
        } else if kind.is_none()
            && (matches!(err.status_code, Some(401 | 403))
                || (!combined_err.is_empty() && AUTH_RE.is_match(&combined_err)))
        {
            kind = Some(AgentErrorKind::Auth);
        } else if kind.is_none()
            && (err.status_code.is_some_and(is_transport_status)
                || (!combined_err.is_empty() && TRANSPORT_RE.is_match(&combined_err)))
        {
            kind = Some(AgentErrorKind::Transport);
        } else if kind.is_none() && !combined_err.is_empty() && CLI_RE.is_match(&combined_err) {
            kind = Some(AgentErrorKind::Cli);
        }
    }

    let combined_text = match (stderr.is_empty(), extra_text.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stderr.to_owned(),
        (true, false) => extra_text.to_owned(),
        (false, false) => format!("{stderr}\n{extra_text}"),
    };

    if !combined_text.is_empty() {
        if retry_after_ms.is_none() {
            retry_after_ms = parse_retry_after_ms(&combined_text);
        }
        if kind != Some(AgentErrorKind::RateLimit) && RATE_LIMIT_RE.is_match(&combined_text) {
            kind = Some(AgentErrorKind::RateLimit);
        } else if kind.is_none() && AUTH_RE.is_match(&combined_text) {
            kind = Some(AgentErrorKind::Auth);
        } else if kind.is_none() && TRANSPORT_RE.is_match(&combined_text) {
            kind = Some(AgentErrorKind::Transport);
        } else if kind.is_none() && CLI_RE.is_match(&combined_text) {
            kind = Some(AgentErrorKind::Cli);
        }
    }

    ErrorClassification {
        kind: kind.unwrap_or(AgentErrorKind::Unknown),
        retry_after_ms,
    }
}

/// Heuristic plain-text token usage fallback (disabled when `structured_usage_only` is `true`).
pub fn parse_plain_text_token_usage(
    stdout: &str,
    stderr: &str,
    model: Option<&str>,
    structured_usage_only: bool,
) -> Option<TokenUsage> {
    if structured_usage_only {
        return None;
    }
    let combined = format!("{stdout}\n{stderr}");
    for pattern in &*PLAIN_TEXT_TOKEN_RES {
        if let Some(caps) = pattern.captures(&combined)
            && let Some(raw_num) = caps.get(1).map(|m| m.as_str())
        {
            let cleaned = raw_num.replace(',', "");
            if let Ok(count) = cleaned.parse::<u64>() {
                let resolved_model = model
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown")
                    .to_owned();
                return Some(TokenUsage {
                    input: count,
                    fresh_input: None,
                    output: 0,
                    cache_read: None,
                    cache_write: None,
                    thought: None,
                    total: count,
                    model: resolved_model,
                    observed_model: None,
                    by_model: None,
                    cost_usd: None,
                    status: Some(UsageStatus::Estimated),
                    structured_only: false,
                });
            }
        }
    }
    None
}

/// Returns `true` for retryable transient error kinds (`RateLimit` or `Transport`).
pub const fn is_transient_error_kind(kind: Option<AgentErrorKind>) -> bool {
    matches!(
        kind,
        Some(AgentErrorKind::RateLimit | AgentErrorKind::Transport)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_retry_after_formats() {
        assert_eq!(parse_retry_after_ms("Retry-After: 30"), Some(30_000));
        assert_eq!(parse_retry_after_ms("retry_after_ms=1500"), Some(1_500));
        assert_eq!(parse_retry_after_ms("Retry-After: 2.5m"), Some(150_000));
        assert_eq!(parse_retry_after_ms("Retry-After: 1h"), Some(3_600_000));
        assert_eq!(
            parse_retry_after_ms("Please try again in about 45 seconds"),
            Some(45_000)
        );
        assert_eq!(
            parse_retry_after_ms("Service available in 250ms"),
            Some(250)
        );

        let base = DateTime::parse_from_rfc2822("Wed, 21 Oct 2026 07:28:00 GMT")
            .unwrap()
            .timestamp_millis();
        assert_eq!(
            parse_retry_after_ms_with_now("Retry-After: Wed, 21 Oct 2026 07:28:15 GMT", base),
            Some(15_000)
        );
        assert_eq!(
            parse_retry_after_ms_with_now("Retry-After: Wed, 21 Oct 2026 07:27:59 GMT", base),
            None
        );
    }

    #[test]
    fn classifies_error_kinds_accurately() {
        let rate = classify_error_kind("HTTP 429 Too Many Requests; Retry-After: 12", &[], "");
        assert_eq!(rate.kind, AgentErrorKind::RateLimit);
        assert_eq!(rate.retry_after_ms, Some(12_000));
        assert!(is_transient_error_kind(Some(rate.kind)));

        let transport = classify_error_kind("503 overloaded", &[], "");
        assert_eq!(transport.kind, AgentErrorKind::Transport);
        assert!(is_transient_error_kind(Some(transport.kind)));

        let auth = classify_error_kind("401 Unauthorized: invalid api key", &[], "");
        assert_eq!(auth.kind, AgentErrorKind::Auth);
        assert!(!is_transient_error_kind(Some(auth.kind)));

        let cli = classify_error_kind("error: unknown option '--bad-flag'", &[], "");
        assert_eq!(cli.kind, AgentErrorKind::Cli);

        let unknown = classify_error_kind("Reached maximum turns", &[], "");
        assert_eq!(unknown.kind, AgentErrorKind::Unknown);
    }

    #[test]
    fn classifies_structured_failure_details() {
        let mut data = Map::new();
        data.insert("retryAfterMs".into(), Value::from(4_200));
        let detail = TransientFailureDetail {
            error_type: Some("overloaded_error".into()),
            message: Some("upstream gateway timeout".into()),
            status_code: Some(503),
            data: Some(data),
        };
        let res = classify_error_kind("", &[detail], "");
        assert_eq!(res.kind, AgentErrorKind::Transport);
        assert_eq!(res.retry_after_ms, Some(4_200));
    }

    #[test]
    fn parses_plain_text_usage_unless_structured_only() {
        let est = parse_plain_text_token_usage("Total tokens: 1,240", "", None, false).unwrap();
        assert_eq!(est.input, 1_240);
        assert_eq!(est.output, 0);
        assert_eq!(est.model, "unknown");
        assert_eq!(est.status, Some(UsageStatus::Estimated));
        assert!(!est.structured_only);

        assert!(parse_plain_text_token_usage("Total tokens: 1,240", "", None, true).is_none());
    }
}
