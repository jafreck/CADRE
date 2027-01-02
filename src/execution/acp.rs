//! One ACP v1 conversation. No process creation, retries, provider credentials or pricing.
use super::*;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::mpsc;

const MAX_FRAME: usize = 65536;
const GRACE: Duration = Duration::from_millis(250);
const MAX_COUNT: u64 = 9_007_199_254_740_991;

#[derive(Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Agent {
    pub prompt: String,
    #[serde(default)]
    pub require: Vec<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    pub quota_key: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cost: Option<Cost>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Cost {
    pub amount: f64,
    pub currency: String,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Update {
    Message { text: String },
    Permission { kind: String, allowed: bool },
    Usage { usage: Usage },
}

#[derive(Debug, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentOutcome {
    pub launched: bool,
    pub stop_reason: Option<String>,
    pub error_code: Option<&'static str>,
    pub retry_after_ms: Option<u32>,
    pub usage: Usage,
    pub model: Option<String>,
    pub events_truncated: bool,
    pub text: String,
}

type Result<T> = std::result::Result<T, &'static str>;

impl Usage {
    fn record(&mut self, usage: &Value, delta: bool) -> Result<()> {
        if !usage.is_object() {
            return Err("INVALID_USAGE");
        }
        for (key, field) in [
            ("inputTokens", &mut self.input_tokens),
            ("outputTokens", &mut self.output_tokens),
            ("totalTokens", &mut self.total_tokens),
        ] {
            let Some(value) = usage.get(key).filter(|v| !v.is_null()) else {
                continue;
            };
            let count = value.as_u64().ok_or("INVALID_USAGE")?;
            let base = if delta { field.unwrap_or(0) } else { 0 };
            *field = Some(
                base.checked_add(count)
                    .filter(|&n| n <= MAX_COUNT)
                    .ok_or("INVALID_USAGE")?,
            );
        }
        Ok(())
    }
}

struct Conversation {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    options: Agent,
    writable: bool,
    session: Option<String>,
    result: AgentOutcome,
    events: Option<mpsc::Sender<Update>>,
    sent: usize,
}

impl Conversation {
    async fn send(&mut self, frame: Value) -> Result<()> {
        let mut data = serde_json::to_vec(&frame).map_err(|_| "INVALID_FRAME")?;
        data.push(b'\n');
        if data.len() > MAX_FRAME {
            return Err("FRAME_LIMIT");
        }
        self.input
            .write_all(&data)
            .await
            .map_err(|_| "DISCONNECTED")
    }

    fn emit(&mut self, update: Update) {
        let Some(tx) = &self.events else {
            return;
        };
        if self.sent >= MAX_UPDATES
            || serde_json::to_vec(&update).unwrap().len() > 8192
            || tx.try_send(update).is_err()
        {
            self.result.events_truncated = true;
        } else {
            self.sent += 1;
        }
    }

    fn update(&mut self, update: &Value) -> Result<()> {
        match update["sessionUpdate"].as_str().ok_or("INVALID_UPDATE")? {
            "agent_message_chunk" if update["content"]["type"] == "text" => {
                let text = update["content"]["text"].as_str().ok_or("INVALID_UPDATE")?;
                if self.result.text.len() + text.len() <= 4096 {
                    self.result.text.push_str(text);
                } else {
                    self.result.events_truncated = true;
                }
                self.emit(Update::Message { text: text.into() });
            }
            "token_usage" => {
                self.result.usage.record(&update["usage"], true)?;
                if let Some(model) = update["model"].as_str().filter(|m| m.len() <= 128) {
                    self.result.model = Some(model.into());
                }
                self.emit(Update::Usage {
                    usage: self.result.usage.clone(),
                });
            }
            "usage_update" => {
                // `used` is context occupancy, not billable usage.
                if let Some(total) = update.get("cumulativeUsage") {
                    self.result.usage = Usage {
                        cost: self.result.usage.cost.take(),
                        ..Usage::default()
                    };
                    if !total.is_null() {
                        self.result.usage.record(total, false)?;
                    }
                }
                if let Some(cost) = update.get("cost") {
                    let cost: Option<Cost> =
                        serde_json::from_value(cost.clone()).map_err(|_| "INVALID_USAGE")?;
                    if cost
                        .as_ref()
                        .is_some_and(|c| c.currency.len() > 16 || c.amount < 0.0)
                    {
                        return Err("INVALID_USAGE");
                    }
                    self.result.usage.cost = cost;
                }
                self.emit(Update::Usage {
                    usage: self.result.usage.clone(),
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn permission(&mut self, params: &Value) -> Result<Value> {
        let kind = params["toolCall"]["kind"].as_str().unwrap_or("unknown");
        let permit = (self.writable || kind == "read")
            && kind != "unknown"
            && self.options.allow.iter().any(|k| k == kind)
            && !self.options.deny.iter().any(|k| k == kind);
        let desired = if permit { "allow_once" } else { "reject_once" };
        let choice = params["options"]
            .as_array()
            .ok_or("INVALID_PERMISSION")?
            .iter()
            .find(|v| v["kind"] == desired)
            .and_then(|v| v["optionId"].as_str());
        self.emit(Update::Permission {
            kind: kind.into(),
            allowed: permit && choice.is_some(),
        });
        Ok(match choice {
            Some(id) => json!({"outcome":{"outcome":"selected","optionId":id}}),
            None => json!({"outcome":{"outcome":"cancelled"}}),
        })
    }

    async fn request(&mut self, id: u32, method: &str, params: Value) -> Result<Value> {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let mut bytes = Vec::new();
            (&mut self.output)
                .take(MAX_FRAME as u64)
                .read_until(b'\n', &mut bytes)
                .await
                .map_err(|_| "DISCONNECTED")?;
            if bytes.is_empty() {
                return Err("DISCONNECTED");
            }
            if !bytes.ends_with(b"\n") {
                return Err("FRAME_LIMIT");
            }
            let msg: Value = serde_json::from_slice(&bytes).map_err(|_| "MALFORMED")?;
            if msg["jsonrpc"] != "2.0" {
                return Err("MALFORMED");
            }
            if let Some(method) = msg["method"].as_str() {
                let params = &msg["params"];
                let session = self
                    .session
                    .as_deref()
                    .is_some_and(|s| params["sessionId"] == s);
                if let Some(peer_id) = msg.get("id") {
                    let reply = if method == "session/request_permission" && session {
                        json!({"jsonrpc":"2.0","id":peer_id,"result":self.permission(params)?})
                    } else {
                        json!({"jsonrpc":"2.0","id":peer_id,"error":{"code":-32601,"message":"Unsupported method"}})
                    };
                    self.send(reply).await?;
                } else if method == "session/update" && session {
                    self.update(&params["update"])?;
                }
                continue;
            }
            if msg["id"] != id || msg.get("error").is_some() == msg.get("result").is_some() {
                return Err("MALFORMED");
            }
            if let Some(error) = msg.get("error") {
                if error["code"] == 429 {
                    self.result.retry_after_ms = error["data"]["retryAfterMs"]
                        .as_u64()
                        .map(|n| n.min(60000) as u32);
                    return Err("RATE_LIMITED");
                }
                return Err("PEER_ERROR");
            }
            return Ok(msg["result"].clone());
        }
    }

    async fn run(&mut self) -> Result<()> {
        let init = self
            .request(
                1,
                "initialize",
                json!({"protocolVersion":1,
            "clientCapabilities":{"session":{"tokenUsage":{}}}}),
            )
            .await?;
        if init["protocolVersion"] != 1 {
            return Err("VERSION_MISMATCH");
        }
        let caps = init["agentCapabilities"]
            .as_object()
            .ok_or("INVALID_CAPABILITIES")?;
        if !self
            .options
            .require
            .iter()
            .all(|key| caps.get(key).is_some_and(|v| v == true || v.is_object()))
        {
            return Err("MISSING_CAPABILITY");
        }
        let new = self
            .request(2, "session/new", json!({"cwd":"/work","mcpServers":[]}))
            .await?;
        let session = new["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 512)
            .ok_or("INVALID_SESSION")?;
        self.session = Some(session.into());
        let prompt =
            json!({"sessionId":session,"prompt":[{"type":"text","text":self.options.prompt}]});
        let done = self.request(3, "session/prompt", prompt).await?;
        if let Some(usage) = done.get("usage").filter(|u| !u.is_null()) {
            self.result.usage.record(usage, false)?;
        }
        let reason = done["stopReason"].as_str().ok_or("INVALID_STOP")?;
        if !matches!(
            reason,
            "end_turn" | "cancelled" | "max_tokens" | "max_turn_requests" | "refusal"
        ) {
            return Err("INVALID_STOP");
        }
        self.result.stop_reason = Some(reason.into());
        Ok(())
    }
}

impl Sandbox {
    pub async fn agent(
        &self,
        launch: Launch,
        options: Agent,
        events: Option<mpsc::Sender<Update>>,
        cancel: Option<oneshot::Receiver<()>>,
    ) -> io::Result<Execution> {
        let effective = self.resolve(&launch)?;
        let deadline = Instant::now() + Duration::from_millis(effective.timeout_ms.into());
        let (mut child, init) = self.spawn(&launch, &effective, true).await?;
        let stderr = tokio::spawn(capture(child.stderr.take().unwrap()));
        let mut peer = Conversation {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            options,
            writable: effective.writable,
            session: None,
            result: AgentOutcome {
                launched: true,
                ..Default::default()
            },
            events,
            sent: 0,
        };
        let status = tokio::select! {
            biased;
            ()=cancelled(cancel)=> Status::Cancelled,
            ()=sleep_until(deadline)=>Status::TimedOut,
            result=peer.run()=>match result {
                Ok(()) if peer.result.stop_reason.as_deref()==Some("cancelled")=>Status::Cancelled,
                Ok(())=>Status::Completed,
                Err(code)=>{peer.result.error_code=Some(code); Status::Failed}
            },
        };
        if matches!(status, Status::Cancelled | Status::TimedOut)
            && let Some(id) = peer.session.take()
        {
            // The peer's reply is not proof that its descendants are gone.
            let _ = timeout(GRACE, async {
                peer.send(
                    json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}),
                )
                .await?;
                child.wait().await.map_err(|_| "DISCONNECTED")
            })
            .await;
        }
        let exit_code = reap(&mut child, init).await?;
        let (stderr, stderr_truncated) = timeout(DRAIN, stderr).await???;
        Ok(Execution {
            report: Report {
                effective,
                status,
                exit_code,
                stdout_truncated: false,
                stderr_truncated,
                proof: None,
                agent: Some(peer.result),
            },
            stdout: vec![],
            stderr,
        })
    }
}
