use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::warn;

use crate::error::{AgentError, Result};
use crate::types::AgentEvent;

const LOG_CHANNEL_CAPACITY: usize = 1024;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LogLine<'a> {
    ts_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    invocation_id: Option<&'a str>,
    event: &'a AgentEvent,
}

/// Non-blocking direct-to-disk JSONL event log sink backed by a dedicated blocking writer task.
#[derive(Debug)]
pub struct FileLogSink {
    tx: Option<mpsc::Sender<String>>,
    writer_task: Option<JoinHandle<Result<()>>>,
    path: PathBuf,
}

impl FileLogSink {
    /// Opens (creating parent directories if needed) `path` for buffered JSONL appending.
    pub async fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let open_path = path.clone();

        let file = tokio::task::spawn_blocking(move || open_log_file(&open_path))
            .await
            .map_err(|e| AgentError::transport(format!("log file open task panicked: {e}")))??;

        let (tx, mut rx) = mpsc::channel::<String>(LOG_CHANNEL_CAPACITY);
        let write_path = path.clone();

        let writer_task = tokio::task::spawn_blocking(move || {
            let mut writer = BufWriter::new(file);
            while let Some(line) = rx.blocking_recv() {
                if let Err(err) = writer
                    .write_all(line.as_bytes())
                    .and_then(|()| writer.write_all(b"\n"))
                {
                    return Err(AgentError::io(
                        format!("failed to write agent log line to {}", write_path.display()),
                        &err,
                    ));
                }
            }
            writer.flush().map_err(|err| {
                AgentError::io(
                    format!("failed to flush agent log file {}", write_path.display()),
                    &err,
                )
            })
        });

        Ok(Self {
            tx: Some(tx),
            writer_task: Some(writer_task),
            path,
        })
    }

    /// Returns the path being written to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Serializes `event` as a JSONL record and enqueues it to the background writer.
    pub async fn write_event(&self, invocation_id: Option<&str>, event: &AgentEvent) -> Result<()> {
        let Some(tx) = self.tx.as_ref() else {
            return Ok(());
        };
        let line = serde_json::to_string(&LogLine {
            ts_ms: now_epoch_ms(),
            invocation_id,
            event,
        })
        .map_err(|e| AgentError::protocol(format!("failed to serialize log event: {e}")))?;

        if tx.send(line).await.is_err() {
            warn!(path = %self.path.display(), "agent log writer closed unexpectedly");
        }
        Ok(())
    }

    /// Closes the channel, waits for all buffered records to be flushed to disk, and
    /// surfaces any I/O failure encountered by the writer task.
    pub async fn finish(mut self) -> Result<()> {
        self.tx.take();
        if let Some(handle) = self.writer_task.take() {
            handle
                .await
                .map_err(|e| AgentError::transport(format!("log writer task panicked: {e}")))??;
        }
        Ok(())
    }
}

fn open_log_file(path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            AgentError::io(
                format!("failed to create log directory {}", parent.display()),
                &err,
            )
        })?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| {
            AgentError::io(
                format!("failed to open agent log file {}", path.display()),
                &err,
            )
        })
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[tokio::test]
    async fn writes_valid_ndjson_lines_and_flushes_cleanly() {
        let dir = std::env::temp_dir().join(format!("cadre-agent-log-{}", Uuid::new_v4()));
        let path = dir.join("nested").join("events.jsonl");

        let sink = FileLogSink::open(&path).await.unwrap();
        sink.write_event(
            Some("inv-1"),
            &AgentEvent::AssistantText {
                text: "hello".to_string(),
            },
        )
        .await
        .unwrap();
        sink.write_event(
            Some("inv-1"),
            &AgentEvent::Thinking {
                text: "reasoning".to_string(),
            },
        )
        .await
        .unwrap();
        sink.finish().await.unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2);

        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["invocationId"], "inv-1");
        assert_eq!(first["event"]["type"], "assistantText");
        assert_eq!(first["event"]["text"], "hello");
        assert!(first["tsMs"].as_u64().unwrap() > 0);

        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["event"]["type"], "thinking");

        let _ = fs::remove_dir_all(&dir);
    }
}
