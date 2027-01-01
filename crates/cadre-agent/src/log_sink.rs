//! Async buffered JSONL & formatted-text agent log sink driven by [`AgentEvent`]s.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::types::{
    AgentEvent, AgentRequest, AgentResponse, AgentRunStatus, BoxAgentFuture, RawStream,
};

/// Lifecycle metadata written atomically to `<id>.meta.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentLogMetadata {
    /// Invocation identifier.
    pub id: String,
    /// Adapter name.
    pub adapter: String,
    /// Requested or observed model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `"running"` while active, or terminal [`AgentRunStatus`] string once finished.
    pub status: String,
    /// RFC 3339 start timestamp.
    pub started_at: String,
    /// RFC 3339 completion timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    /// Execution duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Input token count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Output token count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Prompt-cache read token count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    /// Estimated or provider-reported cost in USD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Error summary if failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Consumer metadata tags.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
    /// Relative log file name (`<id>.log`).
    pub log_file: String,
    /// Relative JSONL event file name (`<id>.jsonl`).
    pub jsonl_file: String,
}

/// Timestamped JSONL envelope written by [`FileAgentLogSink`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentLogRecord {
    /// RFC 3339 timestamp when the event was recorded.
    pub ts: String,
    /// Invocation identifier.
    pub invocation_id: String,
    /// Adapter name.
    pub adapter: String,
    /// Normalized event payload.
    pub event: AgentEvent,
}

fn summarize_tool_args(args: Option<&Value>) -> String {
    let Some(obj) = args.and_then(Value::as_object) else {
        return String::new();
    };
    for key in [
        "path",
        "file_path",
        "filePath",
        "command",
        "pattern",
        "description",
        "query",
        "url",
    ] {
        if let Some(val) = obj.get(key).and_then(Value::as_str) {
            let normalized = val.split_whitespace().collect::<Vec<_>>().join(" ");
            if !normalized.is_empty() {
                if normalized.chars().count() > 100 {
                    let prefix: String = normalized.chars().take(99).collect();
                    return format!("{prefix}…");
                }
                return normalized;
            }
        }
    }
    String::new()
}

/// Format one normalized [`AgentEvent`] into a human-readable log line (or `None` if non-display).
pub fn format_agent_event(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::Text { text, .. } => (!text.is_empty()).then(|| text.clone()),
        AgentEvent::Thinking { text } => {
            (!text.trim().is_empty()).then(|| format!("[thinking] {text}\n"))
        }
        AgentEvent::ToolStart { name, args, .. } => {
            let detail = summarize_tool_args(args.as_ref());
            if detail.is_empty() {
                Some(format!("[tool → {name}]\n"))
            } else {
                Some(format!("[tool → {name}] {detail}\n"))
            }
        }
        AgentEvent::ToolEnd {
            name, ok, error, ..
        } => {
            let mark = if *ok { "✓" } else { "✕" };
            if let Some(err) = error
                && !err.is_empty()
            {
                Some(format!("[tool {mark} {name}]: {err}\n"))
            } else {
                Some(format!("[tool {mark} {name}]\n"))
            }
        }
        AgentEvent::Error { message, .. } => Some(format!("[error] {message}\n")),
        AgentEvent::Raw { stream, text } => match stream {
            RawStream::Stderr => Some(format!("[stderr] {text}")),
            RawStream::Stdout => Some(text.clone()),
        },
        AgentEvent::Usage { .. } => None,
    }
}

fn sanitize_id(id: &str) -> String {
    let mut safe = String::with_capacity(id.len());
    let mut prev_underscore = false;
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            safe.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            safe.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = safe.trim_start_matches('.');
    if trimmed.is_empty() {
        "invocation".to_owned()
    } else {
        trimmed.to_owned()
    }
}

async fn atomic_write_json<T: Serialize>(path: &Path, data: &T) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4()));
    let json = serde_json::to_string_pretty(data).map_err(std::io::Error::other)?;
    let write_res = async {
        let mut f = File::create(&tmp).await?;
        f.write_all(json.as_bytes()).await?;
        f.write_all(b"\n").await?;
        f.flush().await?;
        fs::rename(&tmp, path).await
    }
    .await;
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp).await;
    }
    write_res
}

/// Active per-invocation handle produced by [`AgentLogSink::start`].
pub trait AgentLogHandle: Send + Sync + fmt::Debug {
    /// Record one [`AgentEvent`]. Best-effort; never fails the invocation.
    fn on_event<'a>(&'a self, event: &'a AgentEvent) -> BoxAgentFuture<'a, ()>;

    /// Flush any buffered writes to disk.
    fn flush(&self) -> BoxAgentFuture<'_, ()>;

    /// Finalize metadata, flush all buffers, and close open file descriptors.
    fn close<'a>(
        &'a self,
        response: Option<&'a AgentResponse>,
        error: Option<&'a str>,
    ) -> BoxAgentFuture<'a, ()>;
}

/// Pluggable sink receiving live [`AgentEvent`]s and lifecycle summaries.
pub trait AgentLogSink: Send + Sync + fmt::Debug {
    /// Begin logging for a new invocation.
    fn start<'a>(
        &'a self,
        invocation_id: &'a str,
        adapter: &'a str,
        request: &'a AgentRequest,
    ) -> BoxAgentFuture<'a, Box<dyn AgentLogHandle>>;
}

struct FileLogWriters {
    log_writer: Option<BufWriter<File>>,
    jsonl_writer: Option<BufWriter<File>>,
    closed: bool,
}

/// File-backed log handle produced by [`FileAgentLogSink`].
pub struct FileAgentLogHandle {
    invocation_id: String,
    adapter: String,
    base_meta: AgentLogMetadata,
    meta_path: PathBuf,
    writers: Mutex<FileLogWriters>,
}

impl fmt::Debug for FileAgentLogHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileAgentLogHandle")
            .field("invocation_id", &self.invocation_id)
            .field("adapter", &self.adapter)
            .field("meta_path", &self.meta_path)
            .finish_non_exhaustive()
    }
}

impl FileAgentLogHandle {
    /// Flush buffered log and JSONL output to the OS.
    pub async fn flush_buffers(&self) {
        let mut guard = self.writers.lock().await;
        if let Some(ref mut w) = guard.log_writer {
            let _ = w.flush().await;
        }
        if let Some(ref mut w) = guard.jsonl_writer {
            let _ = w.flush().await;
        }
    }

    /// Flush, write final `<id>.meta.json`, and drop underlying file handles.
    pub async fn finish(&self, response: Option<&AgentResponse>, error: Option<&str>) {
        {
            let mut guard = self.writers.lock().await;
            if let Some(mut w) = guard.log_writer.take() {
                let _ = w.flush().await;
            }
            if let Some(mut w) = guard.jsonl_writer.take() {
                let _ = w.flush().await;
            }
            guard.closed = true;
        }

        let mut meta = self.base_meta.clone();
        meta.completed_at = Some(Utc::now().to_rfc3339());
        if let Some(resp) = response {
            if let Some(ref observed) = resp.model {
                meta.model = Some(observed.clone());
            }
            resp.status.as_str().clone_into(&mut meta.status);
            meta.duration_ms = Some(resp.duration_ms);
            if let Some(ref usage) = resp.usage {
                meta.input_tokens = Some(usage.input);
                meta.output_tokens = Some(usage.output);
                meta.cached_tokens = usage.cache_read;
            }
            meta.cost_usd = resp.cost_usd;
            if let Some(ref err_detail) = resp.error {
                meta.error = Some(err_detail.message.clone());
            }
        } else {
            AgentRunStatus::Failed.as_str().clone_into(&mut meta.status);
            if let Some(err_msg) = error {
                meta.error = Some(err_msg.to_owned());
            }
        }

        let _ = atomic_write_json(&self.meta_path, &meta).await;
    }
}

impl AgentLogHandle for FileAgentLogHandle {
    fn on_event<'a>(&'a self, event: &'a AgentEvent) -> BoxAgentFuture<'a, ()> {
        Box::pin(async move {
            let mut guard = self.writers.lock().await;
            if guard.closed {
                return;
            }
            if let Some(ref mut w) = guard.jsonl_writer {
                let record = AgentLogRecord {
                    ts: Utc::now().to_rfc3339(),
                    invocation_id: self.invocation_id.clone(),
                    adapter: self.adapter.clone(),
                    event: event.clone(),
                };
                if let Ok(line) = serde_json::to_string(&record) {
                    let _ = w.write_all(line.as_bytes()).await;
                    let _ = w.write_all(b"\n").await;
                }
            }
            if let Some(ref mut w) = guard.log_writer
                && let Some(formatted) = format_agent_event(event)
            {
                let _ = w.write_all(formatted.as_bytes()).await;
            }
        })
    }

    fn flush(&self) -> BoxAgentFuture<'_, ()> {
        Box::pin(self.flush_buffers())
    }

    fn close<'a>(
        &'a self,
        response: Option<&'a AgentResponse>,
        error: Option<&'a str>,
    ) -> BoxAgentFuture<'a, ()> {
        Box::pin(self.finish(response, error))
    }
}

/// Best-effort async buffered file log sink writing `<id>.jsonl`, `<id>.log`,
/// and atomic `<id>.meta.json` lifecycle summaries.
#[derive(Debug, Clone)]
pub struct FileAgentLogSink {
    log_dir: PathBuf,
}

impl FileAgentLogSink {
    /// Create a new [`FileAgentLogSink`] targeting `log_dir`.
    pub fn new(log_dir: impl Into<PathBuf>) -> Self {
        Self {
            log_dir: log_dir.into(),
        }
    }

    /// Configured directory where log files are written.
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// Open a concrete [`FileAgentLogHandle`] directly (useful for standalone callers and FFI).
    pub async fn start_handle(
        &self,
        invocation_id: &str,
        adapter: &str,
        model: Option<&str>,
        tags: BTreeMap<String, String>,
    ) -> FileAgentLogHandle {
        let safe_id = sanitize_id(invocation_id);
        let log_file = format!("{safe_id}.log");
        let jsonl_file = format!("{safe_id}.jsonl");
        let log_path = self.log_dir.join(&log_file);
        let jsonl_path = self.log_dir.join(&jsonl_file);
        let meta_path = self.log_dir.join(format!("{safe_id}.meta.json"));

        let base_meta = AgentLogMetadata {
            id: invocation_id.to_owned(),
            adapter: adapter.to_owned(),
            model: model.map(str::to_owned),
            status: "running".to_owned(),
            started_at: Utc::now().to_rfc3339(),
            completed_at: None,
            duration_ms: None,
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            cost_usd: None,
            error: None,
            tags,
            log_file,
            jsonl_file,
        };

        let dir_ok = fs::create_dir_all(&self.log_dir).await.is_ok();
        let log_writer = if dir_ok {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .await
                .ok()
                .map(BufWriter::new)
        } else {
            None
        };
        let jsonl_writer = if dir_ok {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&jsonl_path)
                .await
                .ok()
                .map(BufWriter::new)
        } else {
            None
        };
        if dir_ok {
            let _ = atomic_write_json(&meta_path, &base_meta).await;
        }

        FileAgentLogHandle {
            invocation_id: invocation_id.to_owned(),
            adapter: adapter.to_owned(),
            base_meta,
            meta_path,
            writers: Mutex::new(FileLogWriters {
                log_writer,
                jsonl_writer,
                closed: false,
            }),
        }
    }
}

impl AgentLogSink for FileAgentLogSink {
    fn start<'a>(
        &'a self,
        invocation_id: &'a str,
        adapter: &'a str,
        request: &'a AgentRequest,
    ) -> BoxAgentFuture<'a, Box<dyn AgentLogHandle>> {
        Box::pin(async move {
            let handle = self
                .start_handle(
                    invocation_id,
                    adapter,
                    request.model.as_deref(),
                    request.tags.clone(),
                )
                .await;
            Box::new(handle) as Box<dyn AgentLogHandle>
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TokenUsage;
    use serde_json::json;

    #[test]
    fn formats_agent_events_cleanly() {
        assert_eq!(
            format_agent_event(&AgentEvent::Text {
                text: "hello".into(),
                delta: None,
                message_id: None
            })
            .as_deref(),
            Some("hello")
        );
        assert_eq!(
            format_agent_event(&AgentEvent::Thinking {
                text: "plan".into()
            })
            .as_deref(),
            Some("[thinking] plan\n")
        );
        assert_eq!(
            format_agent_event(&AgentEvent::ToolStart {
                call_id: Some("1".into()),
                name: "Read".into(),
                args: Some(json!({ "file_path": "Cargo.toml" }))
            })
            .as_deref(),
            Some("[tool → Read] Cargo.toml\n")
        );
        assert_eq!(
            format_agent_event(&AgentEvent::ToolEnd {
                call_id: Some("1".into()),
                name: "Read".into(),
                ok: true,
                error: None
            })
            .as_deref(),
            Some("[tool ✓ Read]\n")
        );
        assert_eq!(
            format_agent_event(&AgentEvent::Usage {
                usage: TokenUsage::default()
            }),
            None
        );
    }

    #[tokio::test]
    async fn writes_buffered_jsonl_log_and_atomic_meta() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileAgentLogSink::new(dir.path());
        let mut req = AgentRequest::new("hello", dir.path());
        req.model = Some("gpt-5".into());
        req.tags.insert("stage".into(), "plan".into());

        let handle = sink.start("inv/001", "copilot", &req).await;
        handle
            .on_event(&AgentEvent::Text {
                text: "done\n".into(),
                delta: Some(true),
                message_id: None,
            })
            .await;
        handle
            .on_event(&AgentEvent::ToolStart {
                call_id: Some("tc1".into()),
                name: "Read".into(),
                args: Some(json!({ "path": "README.md" })),
            })
            .await;
        handle.flush().await;

        let resp = AgentResponse {
            ok: true,
            status: AgentRunStatus::Completed,
            adapter: "copilot".into(),
            model: Some("gpt-5".into()),
            text: "done\n".into(),
            exit_code: Some(0),
            duration_ms: 42,
            queue_delay_ms: None,
            timeout_axis: None,
            usage: Some(TokenUsage {
                input: 100,
                output: 20,
                cache_read: Some(50),
                total: 120,
                model: "gpt-5".into(),
                ..TokenUsage::default()
            }),
            cost_usd: Some(0.0042),
            tool_calls: Vec::new(),
            error: None,
            stderr: String::new(),
            raw_stdout: None,
            provider_meta: None,
        };
        handle.close(Some(&resp), None).await;

        let log_content = tokio::fs::read_to_string(dir.path().join("inv_001.log"))
            .await
            .unwrap();
        assert!(log_content.contains("done\n"));
        assert!(log_content.contains("[tool → Read] README.md\n"));

        let jsonl_content = tokio::fs::read_to_string(dir.path().join("inv_001.jsonl"))
            .await
            .unwrap();
        let records: Vec<AgentLogRecord> = jsonl_content
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].invocation_id, "inv/001");

        let meta_raw = tokio::fs::read_to_string(dir.path().join("inv_001.meta.json"))
            .await
            .unwrap();
        let meta: AgentLogMetadata = serde_json::from_str(&meta_raw).unwrap();
        assert_eq!(meta.status, "completed");
        assert_eq!(meta.input_tokens, Some(100));
        assert_eq!(meta.output_tokens, Some(20));
        assert_eq!(meta.cached_tokens, Some(50));
        assert_eq!(meta.tags.get("stage").map(String::as_str), Some("plan"));
    }
}
