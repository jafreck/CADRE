use serde_json::Value;

use crate::error::AgentErrorKind;

/// Maximum retry-after delay accepted from untrusted agent/server output (24 hours).
const MAX_RETRY_AFTER_MS: u64 = 24 * 60 * 60 * 1_000;

/// Result of classifying a JSON-RPC error payload, stderr output, or process failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedError {
    pub kind: AgentErrorKind,
    pub message: String,
    pub retry_after_ms: Option<u64>,
}

/// Classifies an ACP JSON-RPC error object (`{ code, message, data? }`) combined with
/// any captured `stderr` text.
pub fn classify_rpc_error(
    rpc_code: Option<i64>,
    message: &str,
    data: Option<&Value>,
    stderr: &str,
) -> ClassifiedError {
    let mut retry_after_ms = data.and_then(extract_retry_after_from_value);
    if retry_after_ms.is_none() {
        retry_after_ms = extract_retry_after_from_text(message);
    }
    if retry_after_ms.is_none() {
        retry_after_ms = extract_retry_after_from_text(stderr);
    }

    let combined = combine_text(message, data, stderr);
    let kind = classify_from_signals(rpc_code, &combined);

    ClassifiedError {
        kind,
        message: if message.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            message.trim().to_string()
        },
        retry_after_ms,
    }
}

/// Classifies a process failure (exit code + stderr/message) into an `AgentErrorKind`
/// and optional `retry_after_ms`.
pub fn classify_process_error(
    exit_code: Option<i32>,
    message: &str,
    stderr: &str,
) -> ClassifiedError {
    let combined = if stderr.trim().is_empty() {
        message.to_string()
    } else if message.trim().is_empty() {
        stderr.to_string()
    } else {
        format!("{message}\n{stderr}")
    };

    let retry_after_ms =
        extract_retry_after_from_text(message).or_else(|| extract_retry_after_from_text(stderr));

    let kind = match classify_from_signals(None, &combined) {
        AgentErrorKind::Unknown => AgentErrorKind::Process,
        other => other,
    };

    let display_msg = if !message.trim().is_empty() {
        message.trim().to_string()
    } else if !stderr.trim().is_empty() {
        first_non_empty_line(stderr).to_string()
    } else {
        match exit_code {
            Some(code) => format!("agent process exited with status {code}"),
            None => "agent process terminated unexpectedly".to_string(),
        }
    };

    ClassifiedError {
        kind,
        message: display_msg,
        retry_after_ms,
    }
}

/// Extracts a `retry_after_ms` hint from structured JSON data (`retryAfterMs`, `retry_after_ms`,
/// `retryAfter`, `retry_after`).
pub fn extract_retry_after_from_value(value: &Value) -> Option<u64> {
    let obj = value.as_object()?;

    for key in ["retryAfterMs", "retry_after_ms"] {
        if let Some(ms) = obj.get(key).and_then(value_to_ms_raw) {
            return Some(ms.min(MAX_RETRY_AFTER_MS));
        }
    }

    for key in [
        "retryAfter",
        "retry_after",
        "retryAfterSeconds",
        "retry_after_seconds",
    ] {
        if let Some(v) = obj.get(key) {
            if let Some(secs) = value_to_f64(v) {
                return seconds_to_ms(secs);
            }
            if let Some(s) = v.as_str()
                && let Some(ms) = parse_duration_fragment(s)
            {
                return Some(ms.min(MAX_RETRY_AFTER_MS));
            }
        }
    }

    // Check nested `error` or `headers` objects.
    if let Some(nested) = obj.get("error").or_else(|| obj.get("details"))
        && let Some(ms) = extract_retry_after_from_value(nested)
    {
        return Some(ms);
    }
    if let Some(headers) = obj.get("headers").and_then(Value::as_object) {
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("retry-after") {
                if let Some(secs) = value_to_f64(v) {
                    return seconds_to_ms(secs);
                }
                if let Some(s) = v.as_str()
                    && let Some(ms) = parse_duration_fragment(s)
                {
                    return Some(ms.min(MAX_RETRY_AFTER_MS));
                }
            }
        }
    }

    None
}

/// Extracts a `retry_after_ms` hint from free-form error text or `stderr`.
pub fn extract_retry_after_from_text(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    let anchors = [
        "retry-after:",
        "retry-after ",
        "retry_after_ms:",
        "retry_after_ms=",
        "retry_after:",
        "retry after ",
        "try again in ",
        "retry in ",
        "wait ",
        "reset in ",
        "resets in ",
    ];

    for anchor in anchors {
        let mut search_from = 0;
        while let Some(pos) = lower[search_from..].find(anchor) {
            let after_idx = search_from + pos + anchor.len();
            let rest = &lower[after_idx..];
            if anchor.contains("_ms") {
                if let Some(ms) = parse_leading_number(rest).and_then(f64_to_u64_ms) {
                    return Some(ms.min(MAX_RETRY_AFTER_MS));
                }
            } else if let Some(ms) = parse_duration_fragment(rest) {
                return Some(ms.min(MAX_RETRY_AFTER_MS));
            }
            search_from = after_idx;
        }
    }

    None
}

const MAX_RETRY_AFTER_MS_F64: f64 = 86_400_000.0;

const RATE_LIMIT_PATTERNS: &[&str] = &[
    "rate limit",
    "rate_limit",
    "ratelimit",
    "too many requests",
    "quota exceeded",
    "resource_exhausted",
    "overloaded",
    "service unavailable",
    "temporarily overloaded",
    "capacity exceeded",
    "retry-after",
    "http 429",
    "status 429",
    "status code 429",
    "error 429",
    "http 529",
    "status 529",
    "http 503",
    "status 503",
    "503 service",
];

const AUTH_PATTERNS: &[&str] = &[
    "unauthorized",
    "unauthenticated",
    "invalid api key",
    "invalid_api_key",
    "missing api key",
    "authentication failed",
    "authentication error",
    "auth failed",
    "not logged in",
    "login required",
    "expired token",
    "token expired",
    "invalid token",
    "invalid credentials",
    "http 401",
    "status 401",
    "http 403",
    "status 403",
];

const TIMEOUT_PATTERNS: &[&str] = &[
    "timed out",
    "timeout",
    "deadline exceeded",
    "gateway timeout",
    "http 504",
    "http 408",
];

const TRANSPORT_PATTERNS: &[&str] = &[
    "connection refused",
    "connection reset",
    "broken pipe",
    "econnreset",
    "econnrefused",
    "etimedout",
    "enotfound",
    "ehostunreach",
    "dns error",
    "tls error",
    "ssl error",
    "socket hang up",
    "network error",
    "unexpected eof",
    "bad gateway",
    "http 502",
    "status 502",
];

fn classify_from_signals(rpc_code: Option<i64>, text: &str) -> AgentErrorKind {
    let lower = text.to_ascii_lowercase();

    if matches!(rpc_code, Some(-32029 | 429 | 503 | 529))
        || contains_any(&lower, RATE_LIMIT_PATTERNS)
        || has_standalone_code(&lower, "429")
    {
        return AgentErrorKind::RateLimit;
    }

    if matches!(rpc_code, Some(401 | 403 | -32001)) || contains_any(&lower, AUTH_PATTERNS) {
        return AgentErrorKind::Auth;
    }

    if matches!(rpc_code, Some(408 | 504)) || contains_any(&lower, TIMEOUT_PATTERNS) {
        return AgentErrorKind::Timeout;
    }

    if contains_any(&lower, TRANSPORT_PATTERNS) {
        return AgentErrorKind::Transport;
    }

    if matches!(rpc_code, Some(-32700 | -32600 | -32601 | -32602 | -32603)) {
        return AgentErrorKind::Protocol;
    }

    AgentErrorKind::Unknown
}

fn combine_text(message: &str, data: Option<&Value>, stderr: &str) -> String {
    let mut parts = Vec::with_capacity(3);
    if !message.trim().is_empty() {
        parts.push(message.to_string());
    }
    if let Some(d) = data {
        parts.push(d.to_string());
    }
    if !stderr.trim().is_empty() {
        parts.push(stderr.to_string());
    }
    parts.join("\n")
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn has_standalone_code(lower: &str, code: &str) -> bool {
    let bytes = lower.as_bytes();
    let needle = code.as_bytes();
    let mut offset = 0;
    while let Some(pos) = lower[offset..].find(code) {
        let start = offset + pos;
        let end = start + needle.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        offset = end;
    }
    false
}

fn parse_duration_fragment(input: &str) -> Option<u64> {
    let trimmed = input.trim_start();
    let (num, rest) = parse_leading_number_with_rest(trimmed)?;
    let unit = rest
        .trim_start()
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>();

    let ms = match unit.as_str() {
        "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => f64_to_u64_ms(num)?,
        "" | "s" | "sec" | "secs" | "second" | "seconds" => seconds_to_ms(num)?,
        "m" | "min" | "mins" | "minute" | "minutes" => seconds_to_ms(num * 60.0)?,
        "h" | "hr" | "hrs" | "hour" | "hours" => seconds_to_ms(num * 3600.0)?,
        _ => return None,
    };

    Some(ms)
}

fn parse_leading_number(input: &str) -> Option<f64> {
    parse_leading_number_with_rest(input.trim_start()).map(|(n, _)| n)
}

fn parse_leading_number_with_rest(input: &str) -> Option<(f64, &str)> {
    let mut end = 0;
    let mut seen_digit = false;
    let mut seen_dot = false;
    for (idx, ch) in input.char_indices() {
        if ch.is_ascii_digit() {
            seen_digit = true;
            end = idx + ch.len_utf8();
        } else if ch == '.' && !seen_dot && seen_digit {
            seen_dot = true;
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if !seen_digit {
        return None;
    }
    let val = input[..end].parse::<f64>().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    Some((val, &input[end..]))
}

fn value_to_ms_raw(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64() {
        return f64_to_u64_ms(f);
    }
    v.as_str().and_then(|s| s.trim().parse::<u64>().ok())
}

fn value_to_f64(v: &Value) -> Option<f64> {
    if let Some(f) = v.as_f64() {
        return Some(f);
    }
    v.as_str().and_then(|s| s.trim().parse::<f64>().ok())
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn f64_to_u64_ms(val: f64) -> Option<u64> {
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let rounded = val.ceil();
    if rounded >= MAX_RETRY_AFTER_MS_F64 {
        return Some(MAX_RETRY_AFTER_MS);
    }
    Some(rounded as u64)
}

fn seconds_to_ms(secs: f64) -> Option<u64> {
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    f64_to_u64_ms(secs * 1_000.0)
}

fn first_non_empty_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_rate_limit_and_extracts_retry_after() {
        let c1 = classify_rpc_error(
            Some(-32029),
            "HTTP 429 Too Many Requests; Retry-After: 2",
            None,
            "",
        );
        assert_eq!(c1.kind, AgentErrorKind::RateLimit);
        assert_eq!(c1.retry_after_ms, Some(2_000));

        let c2 = classify_rpc_error(
            None,
            "Provider overloaded, try again in 1.5s",
            Some(&serde_json::json!({ "retryAfterMs": 750 })),
            "",
        );
        assert_eq!(c2.kind, AgentErrorKind::RateLimit);
        assert_eq!(c2.retry_after_ms, Some(750));

        let c3 = classify_process_error(Some(1), "", "Error: 503 Service Unavailable. Wait 500ms");
        assert_eq!(c3.kind, AgentErrorKind::RateLimit);
        assert_eq!(c3.retry_after_ms, Some(500));
    }

    #[test]
    fn classifies_auth_transport_timeout_and_protocol() {
        let auth = classify_rpc_error(Some(401), "Invalid API key", None, "");
        assert_eq!(auth.kind, AgentErrorKind::Auth);

        let transport = classify_process_error(Some(1), "", "ECONNRESET: socket hang up");
        assert_eq!(transport.kind, AgentErrorKind::Transport);

        let timeout = classify_rpc_error(Some(504), "Gateway timeout", None, "");
        assert_eq!(timeout.kind, AgentErrorKind::Timeout);

        let proto = classify_rpc_error(Some(-32601), "Method not found", None, "");
        assert_eq!(proto.kind, AgentErrorKind::Protocol);
    }

    #[test]
    fn extracts_retry_after_units() {
        assert_eq!(extract_retry_after_from_text("Retry-After: 3"), Some(3_000));
        assert_eq!(
            extract_retry_after_from_text("please try again in 250ms"),
            Some(250)
        );
        assert_eq!(
            extract_retry_after_from_text("limit resets in 2 minutes"),
            Some(120_000)
        );
    }
}
