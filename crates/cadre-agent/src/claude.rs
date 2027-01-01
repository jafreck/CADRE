//! Anthropic Claude CLI fallback adapter (`claude -p --output-format stream-json --verbose`)
//! executing over `cadre-sandbox::Sandbox::spawn()`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use cadre_sandbox::{BoundedTailBuffer, NetworkPolicy, SpawnRequest, TimeoutPolicy};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::AgentError;
use crate::transient::{classify_error_kind, parse_plain_text_token_usage};
use crate::types::{
    AdapterRuntime, AgentAdapter, AgentEffort, AgentErrorDetail, AgentErrorKind, AgentEvent,
    AgentRequest, AgentResponse, AgentRunStatus, AgentToolCallSummary, BoxAgentFuture,
    McpServerSpec, PreparedLaunch, RawStream, TokenUsage, ToolPolicy, extract_mcp_loopback_ports,
};
use crate::usage::{UsageEvidence, build_token_usage, read_counters, read_fresh_aggregate};

const LONG_PROMPT_STDIN_THRESHOLD: usize = 16_384;
const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const CLAUDE_AUTH_ENV_KEYS: &[&str] = &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"];
const MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

/// Claude CLI output format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClaudeOutputFormat {
    /// Streaming NDJSON events (`--output-format stream-json --verbose`, default).
    #[default]
    StreamJson,
    /// Single JSON result envelope (`--output-format json`).
    Json,
}

impl ClaudeOutputFormat {
    /// CLI flag value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StreamJson => "stream-json",
            Self::Json => "json",
        }
    }
}

/// How the prompt is delivered to the `claude` CLI process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaudePromptTransport {
    /// Pass prompt on stdin (default; safe for arbitrary prompt sizes & special characters).
    #[default]
    Stdin,
    /// Use argv for short prompts (`<= 16 KiB`) and stdin for long prompts.
    Auto,
    /// Always pass prompt via `-p <prompt>` argv.
    Argv,
}

/// MCP config flag encoding format for `--mcp-config`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaudeMcpConfigFormat {
    /// One `--mcp-config '{"name": ...}'` per server (default).
    #[default]
    Bare,
    /// Single `--mcp-config '{"mcpServers": {...}}'`.
    Wrapped,
}

/// Configuration for [`ClaudeStreamJsonAdapter`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeAdapterOptions {
    /// CLI executable (default: `"claude"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_command: Option<String>,
    /// Default model override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Default reasoning effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<AgentEffort>,
    /// Output format (`stream-json` default, or `json`).
    #[serde(default)]
    pub output_format: ClaudeOutputFormat,
    /// Prompt transport (`stdin` default, `auto`, or `argv`).
    #[serde(default)]
    pub prompt_transport: ClaudePromptTransport,
    /// Default total timeout in milliseconds (default: `120_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Restrict built-in tools (`--tools`). Empty `Some(vec![])` disables all built-ins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_in_tools: Option<Vec<String>>,
    /// Default `--allowedTools` list when `request.tools.allow` is unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    /// Pass `--strict-mcp-config`.
    #[serde(default)]
    pub strict_mcp_config: bool,
    /// Encoding for `--mcp-config` (`bare` or `wrapped`).
    #[serde(default)]
    pub mcp_config_format: ClaudeMcpConfigFormat,
    /// Never fall back to heuristic plain-text token usage parsing.
    #[serde(default)]
    pub structured_usage_only: bool,
    /// Additional CLI arguments prepended before `-p`.
    #[serde(default)]
    pub extra_args: Vec<String>,
}

/// Parsed Claude `result` JSON envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedClaudeEnvelope {
    /// Whether the envelope represents a successful result.
    pub ok: bool,
    /// Result text if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Explicitly reported model name if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Provider-reported `total_cost_usd` if present and non-negative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Normalized token usage if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// Error message when `!ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

fn parse_claude_result_record(
    obj: &Map<String, Value>,
    fallback_model: Option<&str>,
) -> Option<ParsedClaudeEnvelope> {
    let has_envelope = obj.contains_key("result")
        || obj.contains_key("usage")
        || obj.contains_key("modelUsage")
        || obj.contains_key("is_error")
        || obj.contains_key("subtype")
        || obj.get("type").and_then(Value::as_str) == Some("result");
    if !has_envelope {
        return None;
    }

    let subtype = obj.get("subtype").and_then(Value::as_str);
    let is_error = obj.get("is_error").and_then(Value::as_bool) == Some(true)
        || subtype == Some("error")
        || subtype.is_some_and(|s| s.starts_with("error_"));

    let text = obj.get("result").and_then(Value::as_str).map(str::to_owned);
    let cost_usd = obj
        .get("total_cost_usd")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0);

    let error_message = if is_error {
        let from_result = text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let from_error = obj
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Some(
            from_result
                .or(from_error)
                .unwrap_or_else(|| "Claude CLI error".to_owned()),
        )
    } else {
        None
    };

    let mut models = BTreeMap::<String, UsageEvidence>::new();
    if let Some(model_usage) = obj.get("modelUsage").and_then(Value::as_object) {
        for (name, raw_usage) in model_usage {
            let key = if name.is_empty() {
                "unknown".to_owned()
            } else {
                name.clone()
            };
            models.insert(key, read_counters(raw_usage, true));
        }
    }

    let reported_model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let measured_models: Vec<&String> = models
        .iter()
        .filter(|(_, ev)| ev.has_counters())
        .map(|(name, _)| name)
        .collect();

    let resolved_model = reported_model
        .clone()
        .or_else(|| {
            if measured_models.len() > 1 {
                Some("mixed".to_owned())
            } else {
                measured_models.first().map(|s| (*s).clone())
            }
        })
        .or_else(|| fallback_model.map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());

    let aggregate = read_fresh_aggregate(obj.get("usage"), &models, true);
    let mut usage = build_token_usage(
        &aggregate,
        &models,
        resolved_model,
        reported_model.clone(),
        true,
        false,
    );
    if let Some(ref mut u) = usage {
        u.cost_usd = cost_usd;
    }

    let has_error_field = obj
        .get("error")
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false));

    Some(ParsedClaudeEnvelope {
        ok: !is_error && !has_error_field,
        text,
        model: reported_model,
        cost_usd,
        usage,
        error_message,
    })
}

/// Parse a standalone Claude `--output-format json` stdout payload.
pub fn parse_claude_json_envelope(
    stdout: &str,
    fallback_model: Option<&str>,
) -> Option<ParsedClaudeEnvelope> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let obj = parsed.as_object()?;
    parse_claude_result_record(obj, fallback_model)
}

/// Incremental parser for Claude `stream-json` stdout lines and stderr chunks.
#[derive(Debug, Default)]
pub struct ClaudeStreamParser {
    fallback_model: Option<String>,
    structured_usage_only: bool,
    line_buffer: String,
    observed_model: Option<String>,
    result_envelope: Option<ParsedClaudeEnvelope>,
    text_segments: Vec<String>,
    tool_calls: Vec<AgentToolCallSummary>,
    tool_names: HashMap<String, String>,
}

/// Finalized parsed output from [`ClaudeStreamParser::finalize`].
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeParsedOutput {
    /// True if exit code == 0, not timed out, and envelope (if any) succeeded.
    pub ok: bool,
    /// Terminal assistant text.
    pub text: String,
    /// Explicitly observed model (never echoed from request defaults).
    pub model: Option<String>,
    /// Normalized usage (structured or optional plain-text fallback).
    pub usage: Option<TokenUsage>,
    /// Provider-reported USD cost if available.
    pub cost_usd: Option<f64>,
    /// Completed tool call summaries.
    pub tool_calls: Vec<AgentToolCallSummary>,
    /// Classified error detail when `!ok`.
    pub error: Option<AgentErrorDetail>,
}

impl ClaudeStreamParser {
    /// Create a new incremental parser.
    pub fn new(fallback_model: Option<String>, structured_usage_only: bool) -> Self {
        Self {
            fallback_model,
            structured_usage_only,
            ..Self::default()
        }
    }

    /// Parse a single complete stdout line (without trailing newline) into [`AgentEvent`]s.
    #[allow(clippy::too_many_lines)]
    pub fn parse_line(&mut self, raw: &str) -> Vec<AgentEvent> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
            return vec![AgentEvent::Raw {
                stream: RawStream::Stdout,
                text: format!("{raw}\n"),
            }];
        };
        let Some(obj) = parsed.as_object() else {
            return vec![AgentEvent::Raw {
                stream: RawStream::Stdout,
                text: format!("{raw}\n"),
            }];
        };
        let Some(event_type) = obj.get("type").and_then(Value::as_str) else {
            return vec![AgentEvent::Raw {
                stream: RawStream::Stdout,
                text: format!("{raw}\n"),
            }];
        };

        let mut events = Vec::new();
        match event_type {
            "system" => {
                if let Some(m) = obj
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.observed_model = Some(m.to_owned());
                }
            }
            "assistant" => {
                let message = obj.get("message").and_then(Value::as_object);
                if let Some(m) = message
                    .and_then(|msg| msg.get("model"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.observed_model = Some(m.to_owned());
                }
                if let Some(content) = message
                    .and_then(|msg| msg.get("content"))
                    .and_then(Value::as_array)
                {
                    for block in content {
                        let Some(b) = block.as_object() else {
                            continue;
                        };
                        match b.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(text) = b.get("text").and_then(Value::as_str)
                                    && !text.is_empty()
                                {
                                    self.text_segments.push(text.to_owned());
                                    events.push(AgentEvent::Text {
                                        text: text.to_owned(),
                                        delta: None,
                                        message_id: None,
                                    });
                                }
                            }
                            Some("thinking") => {
                                if let Some(thinking) = b.get("thinking").and_then(Value::as_str)
                                    && !thinking.is_empty()
                                {
                                    events.push(AgentEvent::Thinking {
                                        text: thinking.to_owned(),
                                    });
                                }
                            }
                            Some("tool_use") => {
                                if let Some(name) = b.get("name").and_then(Value::as_str) {
                                    let call_id =
                                        b.get("id").and_then(Value::as_str).map(str::to_owned);
                                    if let Some(ref cid) = call_id {
                                        self.tool_names.insert(cid.clone(), name.to_owned());
                                    }
                                    events.push(AgentEvent::ToolStart {
                                        call_id,
                                        name: name.to_owned(),
                                        args: b.get("input").cloned(),
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "user" => {
                if let Some(content) = obj
                    .get("message")
                    .and_then(Value::as_object)
                    .and_then(|msg| msg.get("content"))
                    .and_then(Value::as_array)
                {
                    for block in content {
                        let Some(b) = block.as_object() else {
                            continue;
                        };
                        if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                            continue;
                        }
                        let call_id = b
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let name = call_id
                            .as_deref()
                            .and_then(|id| self.tool_names.get(id))
                            .cloned()
                            .unwrap_or_else(|| "tool".to_owned());
                        let ok = b.get("is_error").and_then(Value::as_bool) != Some(true);
                        let error = (!ok)
                            .then(|| b.get("content").and_then(Value::as_str).map(str::to_owned))
                            .flatten();
                        self.tool_calls.push(AgentToolCallSummary {
                            name: name.clone(),
                            ok,
                        });
                        events.push(AgentEvent::ToolEnd {
                            call_id,
                            name,
                            ok,
                            error,
                        });
                    }
                }
            }
            "result" => {
                let fallback = self
                    .observed_model
                    .as_deref()
                    .or(self.fallback_model.as_deref());
                if let Some(env) = parse_claude_result_record(obj, fallback) {
                    if let Some(ref usage) = env.usage {
                        events.push(AgentEvent::Usage {
                            usage: usage.clone(),
                        });
                    }
                    if let Some(ref text) = env.text
                        && !text.is_empty()
                        && self.text_segments.is_empty()
                    {
                        events.push(AgentEvent::Text {
                            text: text.clone(),
                            delta: None,
                            message_id: None,
                        });
                    }
                    if !env.ok {
                        events.push(AgentEvent::Error {
                            message: env
                                .error_message
                                .clone()
                                .unwrap_or_else(|| "Claude CLI error".to_owned()),
                            kind: None,
                            retry_after_ms: None,
                        });
                    }
                    self.result_envelope = Some(env);
                }
            }
            _ => {
                events.push(AgentEvent::Raw {
                    stream: RawStream::Stdout,
                    text: format!("{raw}\n"),
                });
            }
        }
        events
    }

    /// Feed a raw UTF-8 stdout or stderr chunk, returning normalized [`AgentEvent`]s.
    pub fn feed(&mut self, chunk: &str, stream: RawStream) -> Vec<AgentEvent> {
        if stream == RawStream::Stderr {
            if chunk.is_empty() {
                return Vec::new();
            }
            return vec![AgentEvent::Raw {
                stream: RawStream::Stderr,
                text: chunk.to_owned(),
            }];
        }

        let mut events = Vec::new();
        self.line_buffer.push_str(chunk);
        while let Some(pos) = self.line_buffer.find('\n') {
            let mut line = self.line_buffer[..pos].to_owned();
            if line.ends_with('\r') {
                line.pop();
            }
            self.line_buffer.drain(..=pos);
            events.extend(self.parse_line(&line));
        }
        events
    }

    /// Finalize the stream after subprocess exit.
    pub fn finalize(
        mut self,
        exit_code: i32,
        timed_out: bool,
        stdout: &str,
        stderr: &str,
    ) -> ClaudeParsedOutput {
        if !self.line_buffer.trim().is_empty() {
            let remaining = std::mem::take(&mut self.line_buffer);
            let _ = self.parse_line(&remaining);
        }

        let fallback = self
            .observed_model
            .as_deref()
            .or(self.fallback_model.as_deref());
        let envelope = self
            .result_envelope
            .or_else(|| parse_claude_json_envelope(stdout, fallback));

        if let Some(env) = envelope {
            let ok = exit_code == 0 && !timed_out && env.ok;
            let final_observed = env.model.or(self.observed_model);
            let usage = env.usage.or_else(|| {
                parse_plain_text_token_usage(
                    stdout,
                    stderr,
                    final_observed.as_deref().or(self.fallback_model.as_deref()),
                    self.structured_usage_only,
                )
            });
            let error = if ok {
                None
            } else {
                let extra = env.error_message.as_deref().unwrap_or("");
                let classified = classify_error_kind(stderr, &[], extra);
                let message = env
                    .error_message
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let s = stderr.trim();
                        (!s.is_empty()).then(|| s.to_owned())
                    })
                    .unwrap_or_else(|| format!("Exit code: {exit_code}"));
                Some(AgentErrorDetail {
                    message,
                    kind: classified.kind,
                    retry_after_ms: classified.retry_after_ms,
                    code: Some(error_kind_code(classified.kind).to_owned()),
                })
            };
            let text = env.text.unwrap_or_else(|| {
                if self.text_segments.is_empty() {
                    stdout.to_owned()
                } else {
                    self.text_segments.join("\n")
                }
            });
            return ClaudeParsedOutput {
                ok,
                text,
                model: final_observed,
                usage,
                cost_usd: env.cost_usd,
                tool_calls: self.tool_calls,
                error,
            };
        }

        let ok = exit_code == 0 && !timed_out;
        let error = if ok {
            None
        } else {
            let classified = classify_error_kind(stderr, &[], "");
            let message = if stderr.trim().is_empty() {
                format!("Exit code: {exit_code}")
            } else {
                stderr.trim().to_owned()
            };
            Some(AgentErrorDetail {
                message,
                kind: classified.kind,
                retry_after_ms: classified.retry_after_ms,
                code: Some(error_kind_code(classified.kind).to_owned()),
            })
        };

        ClaudeParsedOutput {
            ok,
            text: if self.text_segments.is_empty() {
                stdout.to_owned()
            } else {
                self.text_segments.join("\n")
            },
            model: self.observed_model.clone(),
            usage: parse_plain_text_token_usage(
                stdout,
                stderr,
                self.observed_model
                    .as_deref()
                    .or(self.fallback_model.as_deref()),
                self.structured_usage_only,
            ),
            cost_usd: None,
            tool_calls: self.tool_calls,
            error,
        }
    }
}

fn error_kind_code(kind: AgentErrorKind) -> &'static str {
    match kind {
        AgentErrorKind::RateLimit => "AGENT_RATE_LIMITED",
        AgentErrorKind::Transport => "AGENT_TRANSPORT_ERROR",
        AgentErrorKind::Auth => "AGENT_AUTH_ERROR",
        AgentErrorKind::Cli => "AGENT_CLI_ERROR",
        AgentErrorKind::Unknown => "AGENT_PROTOCOL_ERROR",
    }
}

fn map_claude_mcp_server(spec: &McpServerSpec) -> Value {
    match spec {
        McpServerSpec::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let mut obj = Map::new();
            obj.insert("command".to_owned(), Value::String(command.clone()));
            if !args.is_empty() {
                obj.insert("args".to_owned(), json!(args));
            }
            if !env.is_empty() {
                obj.insert("env".to_owned(), json!(env));
            }
            if let Some(dir) = cwd {
                obj.insert(
                    "cwd".to_owned(),
                    Value::String(dir.to_string_lossy().into_owned()),
                );
            }
            Value::Object(obj)
        }
        McpServerSpec::Http { url, headers } => {
            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("http".to_owned()));
            obj.insert("url".to_owned(), Value::String(url.clone()));
            if !headers.is_empty() {
                obj.insert("headers".to_owned(), json!(headers));
            }
            Value::Object(obj)
        }
    }
}

fn collect_disallowed_tools(policy: Option<&ToolPolicy>) -> Vec<String> {
    let Some(policy) = policy else {
        return Vec::new();
    };
    let mut denied = BTreeSet::new();
    if let Some(ref list) = policy.deny {
        for item in list {
            denied.insert(item.clone());
        }
    }
    if !policy.shell_allowed() {
        denied.insert("Bash".to_owned());
    }
    if !policy.write_allowed() {
        denied.insert("Edit".to_owned());
        denied.insert("Write".to_owned());
        denied.insert("NotebookEdit".to_owned());
    }
    if !policy.delegate_allowed() {
        denied.insert("Task".to_owned());
        denied.insert("Agent".to_owned());
    }
    denied.into_iter().collect()
}

/// Compact `claude -p --output-format stream-json --verbose` fallback adapter
/// implementing [`AgentAdapter`] over `Sandbox::spawn()`.
#[derive(Debug, Clone)]
pub struct ClaudeStreamJsonAdapter {
    cli_command: String,
    options: ClaudeAdapterOptions,
}

impl ClaudeStreamJsonAdapter {
    /// Construct a new [`ClaudeStreamJsonAdapter`].
    pub fn new(options: ClaudeAdapterOptions) -> Self {
        let cli_command = options
            .cli_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("claude")
            .to_owned();
        Self {
            cli_command,
            options,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn build_invocation(
        &self,
        request: &AgentRequest,
    ) -> (
        Vec<String>,
        Option<String>,
        BTreeMap<String, Option<String>>,
    ) {
        let model = request.model.as_deref().or(self.options.model.as_deref());
        let use_stdin = match self.options.prompt_transport {
            ClaudePromptTransport::Stdin => true,
            ClaudePromptTransport::Argv => false,
            ClaudePromptTransport::Auto => request.prompt.len() > LONG_PROMPT_STDIN_THRESHOLD,
        };

        let mut args = self.options.extra_args.clone();
        args.push("-p".to_owned());
        if !use_stdin {
            args.push(request.prompt.clone());
        }

        if let Some(ref sys) = request.system_prompt
            && !sys.is_empty()
        {
            args.push("--append-system-prompt".to_owned());
            args.push(sys.clone());
        }
        if let Some(effort) = request.effort.or(self.options.effort) {
            args.push("--effort".to_owned());
            args.push(effort.as_str().to_owned());
        }
        if let Some(ref fs) = request.filesystem {
            for dir in &fs.add_dirs {
                args.push("--add-dir".to_owned());
                args.push(dir.to_string_lossy().into_owned());
            }
        }

        let built_in_tools: Option<Vec<String>> = request
            .provider_options
            .get("builtInTools")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .map(|v| v.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .or_else(|| self.options.built_in_tools.clone());
        if let Some(ref tools) = built_in_tools {
            args.push("--tools".to_owned());
            args.push(tools.join(","));
        }

        let allowed = request
            .tools
            .as_ref()
            .and_then(|t| t.allow.as_ref())
            .or(self.options.allowed_tools.as_ref());
        if let Some(list) = allowed
            && !list.is_empty()
        {
            args.push("--allowedTools".to_owned());
            args.push(list.join(","));
        }

        let disallowed = collect_disallowed_tools(request.tools.as_ref());
        if !disallowed.is_empty() {
            args.push("--disallowedTools".to_owned());
            args.push(disallowed.join(","));
        }

        let strict_mcp = request
            .provider_options
            .get("strictMcpConfig")
            .and_then(Value::as_bool)
            .unwrap_or(self.options.strict_mcp_config);
        if strict_mcp {
            args.push("--strict-mcp-config".to_owned());
        }

        args.push("--output-format".to_owned());
        args.push(self.options.output_format.as_str().to_owned());
        if self.options.output_format == ClaudeOutputFormat::StreamJson {
            args.push("--verbose".to_owned());
        }
        if let Some(m) = model {
            args.push("--model".to_owned());
            args.push(m.to_owned());
        }

        if !request.mcp_servers.is_empty() {
            let mut mapped = Map::new();
            for (name, spec) in &request.mcp_servers {
                mapped.insert(name.clone(), map_claude_mcp_server(spec));
            }
            match self.options.mcp_config_format {
                ClaudeMcpConfigFormat::Wrapped => {
                    let wrapped = json!({ "mcpServers": mapped });
                    args.push("--mcp-config".to_owned());
                    args.push(wrapped.to_string());
                }
                ClaudeMcpConfigFormat::Bare => {
                    for (name, cfg) in mapped {
                        let single = json!({ name: cfg });
                        args.push("--mcp-config".to_owned());
                        args.push(single.to_string());
                    }
                }
            }
        }

        let mut env = BTreeMap::new();
        for key in CLAUDE_AUTH_ENV_KEYS {
            if !request.env.contains_key(*key)
                && let Ok(val) = std::env::var(key)
                && !val.is_empty()
            {
                env.insert((*key).to_owned(), Some(val));
            }
        }
        for (k, v) in &request.env {
            env.insert(k.clone(), v.clone());
        }

        let stdin_payload = use_stdin.then(|| request.prompt.clone());
        (args, stdin_payload, env)
    }

    fn default_timeout(&self) -> TimeoutPolicy {
        TimeoutPolicy {
            total: Some(Duration::from_millis(
                self.options.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
            )),
            inactivity: None,
            progress: None,
        }
    }
}

impl AgentAdapter for ClaudeStreamJsonAdapter {
    fn name(&self) -> &'static str {
        "claude"
    }

    fn default_model(&self) -> Option<&str> {
        self.options.model.as_deref()
    }

    fn prepare_launch<'a>(
        &'a self,
        request: &'a AgentRequest,
        _confined: bool,
    ) -> BoxAgentFuture<'a, Result<PreparedLaunch, AgentError>> {
        Box::pin(async move {
            let (args, _stdin, env) = self.build_invocation(request);
            let mut readable = Vec::new();
            if let Some(ref fs) = request.filesystem {
                readable.extend(fs.readable_roots.iter().cloned());
                readable.extend(fs.add_dirs.iter().cloned());
            }
            Ok(PreparedLaunch {
                adapter: "claude".to_owned(),
                command: self.cli_command.clone(),
                args,
                cwd: request.cwd.clone(),
                allowed_loopback_ports: extract_mcp_loopback_ports(&request.mcp_servers),
                allow_local_loopback: false,
                env,
                writable_roots: request
                    .filesystem
                    .as_ref()
                    .and_then(|fs| fs.writable_roots.clone()),
                readable_roots: readable,
                scratch_files: Vec::new(),
                timeout: request.timeout.or_else(|| Some(self.default_timeout())),
            })
        })
    }

    #[allow(clippy::too_many_lines)]
    fn invoke<'a>(
        &'a self,
        request: &'a AgentRequest,
        runtime: AdapterRuntime,
    ) -> BoxAgentFuture<'a, Result<AgentResponse, AgentError>> {
        Box::pin(async move {
            let started_at = Instant::now();
            let (args, stdin_payload, env) = self.build_invocation(request);
            let mut readable = Vec::new();
            if let Some(ref fs) = request.filesystem {
                readable.extend(fs.readable_roots.iter().cloned());
                readable.extend(fs.add_dirs.iter().cloned());
            }

            let mut spawn_req = SpawnRequest::new(&self.cli_command, &request.cwd);
            spawn_req.args = args;
            spawn_req.network = NetworkPolicy::Online {
                allowed_loopback_ports: runtime.mcp_loopback_ports.clone(),
                allow_local_loopback: false,
                listeners: Vec::new(),
            };
            spawn_req.writable_roots = request
                .filesystem
                .as_ref()
                .and_then(|fs| fs.writable_roots.clone());
            spawn_req.readable_roots = readable;
            spawn_req.env = env;
            spawn_req.timeout = request.timeout.or_else(|| Some(self.default_timeout()));

            let mut child = runtime.sandbox.spawn(spawn_req).await?;
            let progress = child.progress_handle();

            // Forward cooperative cancel_rx to child progress handle.
            let mut cancel_rx = runtime.cancel_rx.clone();
            let progress_for_cancel = progress.clone();
            let cancel_task = tokio::spawn(async move {
                if let Some(reason) = cancel_rx.borrow().clone() {
                    progress_for_cancel.cancel(Some(reason));
                    return;
                }
                if cancel_rx.changed().await.is_ok()
                    && let Some(reason) = cancel_rx.borrow().clone()
                {
                    progress_for_cancel.cancel(Some(reason));
                }
            });

            // Write prompt to stdin and close stdin cleanly.
            if let Some(mut stdin_pipe) = child.take_stdin() {
                tokio::spawn(async move {
                    if let Some(payload) = stdin_payload {
                        let _ = stdin_pipe.write_all(payload.as_bytes()).await;
                    }
                    let _ = stdin_pipe.shutdown().await;
                });
            }

            let model = request.model.clone().or_else(|| self.options.model.clone());
            let structured_only =
                request.structured_usage_only || self.options.structured_usage_only;
            let parser = std::sync::Arc::new(std::sync::Mutex::new(ClaudeStreamParser::new(
                model,
                structured_only,
            )));

            let stdout_pipe = child.take_stdout();
            let stderr_pipe = child.take_stderr();

            let parser_out = std::sync::Arc::clone(&parser);
            let events_out = runtime.events.clone();
            let progress_out = progress.clone();
            let stdout_task = tokio::spawn(async move {
                let mut tail = BoundedTailBuffer::new(Some(MAX_CAPTURE_BYTES));
                if let Some(mut pipe) = stdout_pipe {
                    let mut buf = [0u8; 8192];
                    while let Ok(n) = pipe.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        progress_out.note_activity();
                        tail.push(&buf[..n]);
                        let chunk = String::from_utf8_lossy(&buf[..n]);
                        let emitted = parser_out
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .feed(&chunk, RawStream::Stdout);
                        for ev in emitted {
                            if ev.is_progress_event() {
                                progress_out.note_progress();
                            }
                            let _ = events_out.send(ev);
                        }
                    }
                }
                tail.into_string_lossy()
            });

            let parser_err = std::sync::Arc::clone(&parser);
            let events_err = runtime.events.clone();
            let progress_err = progress.clone();
            let stderr_task = tokio::spawn(async move {
                let mut tail = BoundedTailBuffer::new(Some(MAX_CAPTURE_BYTES));
                if let Some(mut pipe) = stderr_pipe {
                    let mut buf = [0u8; 8192];
                    while let Ok(n) = pipe.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        progress_err.note_activity();
                        tail.push(&buf[..n]);
                        let chunk = String::from_utf8_lossy(&buf[..n]);
                        let emitted = parser_err
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .feed(&chunk, RawStream::Stderr);
                        for ev in emitted {
                            let _ = events_err.send(ev);
                        }
                    }
                }
                tail.into_string_lossy()
            });

            let exec_res = child.wait().await?;
            cancel_task.abort();
            let stdout_text = stdout_task.await.unwrap_or_default();
            let stderr_text = stderr_task.await.unwrap_or_default();

            let owned_parser = std::sync::Arc::try_unwrap(parser).map_or_else(
                |arc| {
                    std::mem::take(
                        &mut *arc
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    )
                },
                |m| {
                    m.into_inner()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                },
            );

            let parsed = owned_parser.finalize(
                exec_res.exit_code,
                exec_res.timed_out,
                &stdout_text,
                &stderr_text,
            );

            let duration_ms = exec_res
                .duration_ms
                .max(u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX));
            let cancelled = exec_res.cancelled || runtime.cancel_rx.borrow().is_some();
            let status = if cancelled {
                AgentRunStatus::Cancelled
            } else if exec_res.timed_out {
                AgentRunStatus::TimedOut
            } else if parsed.ok {
                AgentRunStatus::Completed
            } else {
                AgentRunStatus::Failed
            };
            let ok = status == AgentRunStatus::Completed;

            let error = if ok {
                None
            } else if cancelled {
                Some(AgentErrorDetail {
                    message: exec_res
                        .cancel_reason
                        .or_else(|| runtime.cancel_rx.borrow().clone())
                        .unwrap_or_else(|| "Agent invocation cancelled".to_owned()),
                    kind: AgentErrorKind::Unknown,
                    retry_after_ms: None,
                    code: Some("AGENT_CANCELLED".to_owned()),
                })
            } else if exec_res.timed_out {
                Some(AgentErrorDetail {
                    message: "Agent invocation timed out".to_owned(),
                    kind: AgentErrorKind::Unknown,
                    retry_after_ms: None,
                    code: Some("AGENT_TIMEOUT".to_owned()),
                })
            } else {
                parsed.error
            };

            Ok(AgentResponse {
                ok,
                status,
                adapter: "claude".to_owned(),
                model: parsed.model,
                text: parsed.text,
                exit_code: Some(exec_res.exit_code),
                duration_ms,
                queue_delay_ms: None,
                timeout_axis: exec_res.timeout_axis,
                usage: parsed.usage,
                cost_usd: parsed.cost_usd,
                tool_calls: parsed.tool_calls,
                error,
                stderr: stderr_text,
                raw_stdout: Some(stdout_text),
                provider_meta: None,
            })
        })
    }
}

/// Construct the built-in Claude CLI `stream-json` fallback adapter.
pub fn claude(options: ClaudeAdapterOptions) -> ClaudeStreamJsonAdapter {
    ClaudeStreamJsonAdapter::new(options)
}
