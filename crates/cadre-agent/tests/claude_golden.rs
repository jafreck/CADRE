//! Golden transcript parity tests against `fixtures/golden/agent/claude-stream-json.json`.

use std::path::PathBuf;

use cadre_agent::{
    AgentErrorKind, AgentEvent, ClaudeStreamParser, RawStream, UsageStatus,
    parse_claude_json_envelope,
};
use serde_json::Value;

fn load_golden_fixture() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/golden/agent/claude-stream-json.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    serde_json::from_str(&raw).expect("valid golden fixture JSON")
}

#[test]
#[allow(clippy::too_many_lines)]
fn matches_all_golden_claude_stream_cases() {
    let fixture = load_golden_fixture();
    let cases = fixture["streamCases"].as_array().expect("streamCases");
    assert_eq!(cases.len(), 4);

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let model = case["adapterOptions"]["model"].as_str().map(str::to_owned);
        let exit_code = i32::try_from(case["exitCode"].as_i64().unwrap()).unwrap();
        let stderr = case["stderr"].as_str().unwrap();
        let lines = case["lines"].as_array().unwrap();

        let mut parser = ClaudeStreamParser::new(model, false);
        let mut events = Vec::new();
        let mut stdout = String::new();
        for line_val in lines {
            let line = line_val.as_str().unwrap();
            stdout.push_str(line);
            stdout.push('\n');
            events.extend(parser.feed(&format!("{line}\n"), RawStream::Stdout));
        }
        if !stderr.is_empty() {
            events.extend(parser.feed(stderr, RawStream::Stderr));
        }

        let expected_events = case["expectedEvents"].as_array().unwrap();
        assert_eq!(
            events.len(),
            expected_events.len(),
            "case `{id}` event count mismatch: got {events:?}"
        );

        for (idx, (actual, expected)) in events.iter().zip(expected_events.iter()).enumerate() {
            let exp_type = expected["type"].as_str().unwrap();
            match (actual, exp_type) {
                (AgentEvent::Text { text, .. }, "text")
                | (AgentEvent::Thinking { text }, "thinking") => {
                    assert_eq!(
                        text,
                        expected["text"].as_str().unwrap(),
                        "case `{id}` ev {idx}"
                    );
                }
                (
                    AgentEvent::ToolStart {
                        call_id,
                        name,
                        args,
                    },
                    "tool_start",
                ) => {
                    assert_eq!(
                        name,
                        expected["name"].as_str().unwrap(),
                        "case `{id}` ev {idx}"
                    );
                    assert_eq!(
                        call_id.as_deref(),
                        expected["callId"].as_str(),
                        "case `{id}` ev {idx}"
                    );
                    assert_eq!(
                        args.as_ref(),
                        Some(&expected["args"]),
                        "case `{id}` ev {idx}"
                    );
                }
                (
                    AgentEvent::ToolEnd {
                        call_id,
                        name,
                        ok,
                        error,
                    },
                    "tool_end",
                ) => {
                    assert_eq!(
                        name,
                        expected["name"].as_str().unwrap(),
                        "case `{id}` ev {idx}"
                    );
                    assert_eq!(
                        *ok,
                        expected["ok"].as_bool().unwrap(),
                        "case `{id}` ev {idx}"
                    );
                    assert_eq!(
                        call_id.as_deref(),
                        expected["callId"].as_str(),
                        "case `{id}` ev {idx}"
                    );
                    assert_eq!(
                        error.as_deref(),
                        expected["error"].as_str(),
                        "case `{id}` ev {idx}"
                    );
                }
                (AgentEvent::Usage { usage }, "usage") => {
                    let eu = &expected["usage"];
                    assert_eq!(
                        usage.input,
                        eu["input"].as_u64().unwrap(),
                        "case `{id}` ev {idx}"
                    );
                    assert_eq!(
                        usage.output,
                        eu["output"].as_u64().unwrap(),
                        "case `{id}` ev {idx}"
                    );
                    assert_eq!(
                        usage.cache_read,
                        eu["cachedInput"].as_u64(),
                        "case `{id}` ev {idx}"
                    );
                    assert_eq!(
                        usage.cache_write,
                        eu["cacheWriteInput"].as_u64(),
                        "case `{id}` ev {idx}"
                    );
                    assert_eq!(
                        usage.fresh_input,
                        eu["freshInput"].as_u64(),
                        "case `{id}` ev {idx}"
                    );
                    assert_eq!(
                        usage.model,
                        eu["model"].as_str().unwrap(),
                        "case `{id}` ev {idx}"
                    );
                }
                (AgentEvent::Error { message, .. }, "error") => {
                    assert_eq!(
                        message,
                        expected["message"].as_str().unwrap(),
                        "case `{id}` ev {idx}"
                    );
                }
                (AgentEvent::Raw { stream, text }, "raw") => {
                    let exp_stream = match expected["stream"].as_str().unwrap() {
                        "stderr" => RawStream::Stderr,
                        _ => RawStream::Stdout,
                    };
                    assert_eq!(*stream, exp_stream, "case `{id}` ev {idx}");
                    assert_eq!(
                        text,
                        expected["text"].as_str().unwrap(),
                        "case `{id}` ev {idx}"
                    );
                }
                other => panic!("case `{id}` ev {idx} type mismatch: {other:?}"),
            }
        }

        let finalized = parser.finalize(exit_code, false, &stdout, stderr);
        let exp_res = &case["expectedResult"];
        assert_eq!(
            finalized.ok,
            exp_res["ok"].as_bool().unwrap(),
            "case `{id}` ok"
        );
        assert_eq!(
            finalized.text,
            exp_res["text"].as_str().unwrap(),
            "case `{id}` text"
        );
        assert_eq!(
            finalized.model.as_deref(),
            exp_res["model"].as_str(),
            "case `{id}` model"
        );
        if let Some(exp_cost) = exp_res["costUsd"].as_f64() {
            assert!(
                (finalized.cost_usd.unwrap() - exp_cost).abs() < 1e-9,
                "case `{id}` cost"
            );
        }

        let usage = finalized.usage.expect("usage expected");
        let eu = &exp_res["usage"];
        assert_eq!(
            usage.input,
            eu["input"].as_u64().unwrap(),
            "case `{id}` input"
        );
        assert_eq!(
            usage.output,
            eu["output"].as_u64().unwrap(),
            "case `{id}` output"
        );
        assert_eq!(
            usage.cache_read,
            eu["cachedInput"].as_u64(),
            "case `{id}` cachedInput"
        );
        assert_eq!(
            usage.cache_write,
            eu["cacheWriteInput"].as_u64(),
            "case `{id}` cacheWriteInput"
        );
        assert_eq!(
            usage.model,
            eu["model"].as_str().unwrap(),
            "case `{id}` usage.model"
        );
        let exp_status = match eu["status"].as_str().unwrap() {
            "complete" => UsageStatus::Complete,
            "partial" => UsageStatus::Partial,
            "estimated" => UsageStatus::Estimated,
            other => panic!("unexpected status {other}"),
        };
        assert_eq!(usage.status, Some(exp_status), "case `{id}` status");

        if let Some(exp_err) = exp_res.get("error").and_then(Value::as_object) {
            let actual_err = finalized.error.expect("expected error");
            assert_eq!(
                actual_err.message,
                exp_err["message"].as_str().unwrap(),
                "case `{id}` err.msg"
            );
            let exp_kind = match exp_err["kind"].as_str().unwrap() {
                "rate-limit" => AgentErrorKind::RateLimit,
                "transport" => AgentErrorKind::Transport,
                "auth" => AgentErrorKind::Auth,
                "cli" => AgentErrorKind::Cli,
                _ => AgentErrorKind::Unknown,
            };
            assert_eq!(actual_err.kind, exp_kind, "case `{id}` err.kind");
        }
    }
}

#[test]
fn matches_all_golden_claude_envelope_cases() {
    let fixture = load_golden_fixture();
    let cases = fixture["envelopeCases"].as_array().expect("envelopeCases");
    assert_eq!(cases.len(), 2);

    for case in cases {
        let id = case["id"].as_str().unwrap();
        let raw = case["raw"].as_str().unwrap();
        let parsed = parse_claude_json_envelope(raw, None);
        if case["expected"].is_null() {
            assert!(parsed.is_none(), "case `{id}` expected None");
            continue;
        }
        let env = parsed.unwrap_or_else(|| panic!("case `{id}` expected Some"));
        let exp = &case["expected"];
        assert_eq!(env.ok, exp["ok"].as_bool().unwrap(), "case `{id}` ok");
        assert_eq!(
            env.text.as_deref(),
            exp["text"].as_str(),
            "case `{id}` text"
        );
        assert_eq!(
            env.error_message.as_deref(),
            exp["errorMessage"].as_str(),
            "case `{id}` errorMessage"
        );
        let usage = env.usage.expect("usage");
        let eu = &exp["usage"];
        assert_eq!(
            usage.input,
            eu["input"].as_u64().unwrap(),
            "case `{id}` input"
        );
        assert_eq!(
            usage.output,
            eu["output"].as_u64().unwrap(),
            "case `{id}` output"
        );
        assert_eq!(
            usage.model,
            eu["model"].as_str().unwrap(),
            "case `{id}` model"
        );
        assert_eq!(
            usage.status,
            Some(UsageStatus::Complete),
            "case `{id}` status"
        );
        assert_eq!(
            usage.by_model.as_ref().unwrap().len(),
            2,
            "case `{id}` byModel"
        );
    }
}
