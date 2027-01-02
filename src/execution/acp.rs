//! One ACP v1 conversation. No process creation, retries, provider credentials or pricing.
use super::transcript::{Recorder, Sink};
use super::*;
use crate::schema::{self, Schema};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};

const MAX_FRAME: usize = 65536;
const GRACE: Duration = Duration::from_millis(250);
const MAX_COUNT: u64 = 9_007_199_254_740_991;

#[derive(Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Agent {
    pub prompt: String,
    pub output: Option<OutputRequest>,
    pub transcript: Option<String>,
    #[serde(default)]
    pub require: Vec<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    pub quota_key: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(
    tag = "mode",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum OutputRequest {
    Text { max_bytes: usize },
    Json { max_bytes: usize, schema: Schema },
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(tag = "mode", content = "value", rename_all = "camelCase")]
pub enum AgentOutput {
    Text(String),
    Json(Value),
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Transcript {
    pub id: String,
    pub complete: bool,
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

#[derive(Debug, Default, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentOutcome {
    pub launched: bool,
    pub stop_reason: Option<String>,
    pub error_code: Option<&'static str>,
    pub retry_after_ms: Option<u32>,
    pub usage: Usage,
    pub model: Option<String>,
    pub output: Option<AgentOutput>,
    pub transcript: Option<Transcript>,
    pub recording_error: bool,
    pub cleanup_error: bool,
}

type Result<T> = std::result::Result<T, &'static str>;

// Copilot starts a new message after tool activity. Require exactly one
// identified text message in the final segment, not the last plausible JSON.
struct Answer {
    limit: usize,
    validator: Option<jsonschema::Validator>,
    message: Option<String>,
    previous: Option<String>,
    text: String,
    error: Option<&'static str>,
}

impl Answer {
    fn new(request: &OutputRequest, budget: usize) -> Result<Self> {
        let (limit, validator) = match request {
            OutputRequest::Text { max_bytes } => (*max_bytes, None),
            OutputRequest::Json { max_bytes, schema } => (*max_bytes, Some(schema.compile()?)),
        };
        if limit == 0 || limit > budget || limit > (isize::MAX as usize - MAX_FRAME) / 6 {
            return Err("INVALID_RESULT_LIMIT");
        }
        Ok(Self {
            limit,
            validator,
            message: None,
            previous: None,
            text: String::new(),
            error: None,
        })
    }

    fn tool(&mut self) {
        if self.message.is_some() {
            self.previous = self.message.take();
        }
        self.text.clear();
        self.error = None;
    }

    fn fragment(&mut self, update: &Value) {
        if self.error.is_some() {
            return;
        }
        let Some(id) = update["messageId"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
        else {
            self.error = Some("AMBIGUOUS_RESULT");
            return;
        };
        if self.previous.as_deref() == Some(id)
            || self.message.get_or_insert_with(|| id.into()) != id
        {
            self.error = Some("AMBIGUOUS_RESULT");
            return;
        }
        let content = &update["content"];
        if let Some(text) = content["text"]
            .as_str()
            .filter(|_| content["type"] == "text")
        {
            if text.len() > self.limit - self.text.len() {
                self.error = Some("RESULT_TOO_LARGE");
            } else {
                self.text.push_str(text);
            }
        } else {
            self.error = Some("UNSUPPORTED_CONTENT");
        }
    }

    fn finish(self) -> Result<AgentOutput> {
        if let Some(error) = self.error {
            return Err(error);
        }
        self.message.ok_or("MISSING_RESULT")?;
        match self.validator {
            None => Ok(AgentOutput::Text(self.text)),
            Some(validator) => {
                schema::decode(self.text.as_bytes(), &validator).map(AgentOutput::Json)
            }
        }
    }
}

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
    recording: Option<Sink>,
    answer: Option<Answer>,
    frame_limit: usize,
}

impl Conversation {
    async fn send(&mut self, frame: Value) -> Result<()> {
        let mut data = serde_json::to_vec(&frame).map_err(|_| "INVALID_FRAME")?;
        data.push(b'\n');
        if data.len() > self.frame_limit {
            return Err("FRAME_LIMIT");
        }
        let mut rest = data.as_slice();
        while !rest.is_empty() {
            let permit = reserve(&self.recording).await?;
            let n = self
                .input
                .write(&rest[..rest.len().min(8192)])
                .await
                .map_err(|_| "DISCONNECTED")?;
            if n == 0 {
                return Err("DISCONNECTED");
            }
            if let Some(p) = permit {
                p.record(1, &rest[..n]);
            }
            rest = &rest[n..];
        }
        Ok(())
    }

    fn update(&mut self, update: &Value) -> Result<()> {
        match update["sessionUpdate"].as_str().ok_or("INVALID_UPDATE")? {
            "agent_message_chunk" => {
                if let Some(answer) = &mut self.answer {
                    answer.fragment(update);
                }
            }
            "tool_call" | "tool_call_update" => {
                if let Some(answer) = &mut self.answer {
                    answer.tool();
                }
            }
            "token_usage" => {
                self.result.usage.record(&update["usage"], true)?;
                if let Some(model) = update["model"].as_str().filter(|m| m.len() <= 128) {
                    self.result.model = Some(model.into());
                }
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
        if let Some(answer) = &mut self.answer {
            answer.tool();
        }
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
            loop {
                let data = self.output.fill_buf().await.map_err(|_| "DISCONNECTED")?;
                if data.is_empty() {
                    return Err("DISCONNECTED");
                }
                let end = data.iter().position(|&b| b == b'\n');
                let n = end.map_or(data.len(), |i| i + 1);
                if bytes.len() + n > self.frame_limit {
                    return Err("FRAME_LIMIT");
                }
                if let Some(p) = reserve(&self.recording).await? {
                    p.record(2, &data[..n]);
                }
                bytes.extend_from_slice(&data[..n]);
                self.output.consume(n);
                if end.is_some() {
                    break;
                }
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
        if self.answer.is_some()
            && !(init["agentInfo"]["name"] == "Copilot"
                && init["agentInfo"]["version"] == "1.0.129")
            && caps.get("cadreFinalMessage") != Some(&json!(true))
        {
            return Err("UNSUPPORTED_RESULT");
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
        if reason == "end_turn" {
            if let Some(answer) = self.answer.take() {
                self.result.output = Some(answer.finish()?);
            }
        } else if reason != "cancelled" {
            return Err("INCOMPLETE_TURN");
        }
        Ok(())
    }
}

async fn reserve(sink: &Option<Sink>) -> Result<Option<transcript::Permit<'_>>> {
    match sink {
        Some(sink) => sink.reserve().await.map(Some),
        None => Ok(None),
    }
}

async fn drain(mut pipe: impl AsyncRead + Unpin, sink: Option<Sink>, channel: u8) -> Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let n = pipe.read(&mut buffer).await.map_err(|_| "DRAIN_FAILED")?;
        if n == 0 {
            return Ok(());
        }
        if let Some(p) = reserve(&sink).await? {
            p.record(channel, &buffer[..n]);
        }
    }
}

impl Sandbox {
    pub async fn agent(
        &self,
        launch: Launch,
        options: Agent,
        mut cancel: Option<oneshot::Receiver<()>>,
    ) -> io::Result<Execution> {
        let effective = self.resolve(&launch)?;
        let deadline = Instant::now() + Duration::from_millis(effective.timeout_ms.into());
        let mut result = AgentOutcome::default();
        let budget = self.policy.max_result_bytes.unwrap_or(DEFAULT_RESULT_BYTES);
        let answer = match options
            .output
            .as_ref()
            .map(|r| Answer::new(r, budget))
            .transpose()
        {
            Ok(answer) => answer,
            Err(code) => {
                result.error_code = Some(code);
                return Ok(Execution::unlaunched(
                    effective,
                    Status::Failed,
                    Some(result),
                ));
            }
        };
        let mut recorder = None;
        if let Some(id) = options.transcript.clone() {
            let directory = self.logs.as_ref().map(File::try_clone).transpose()?;
            let open = tokio::task::spawn_blocking(move || {
                Recorder::open(
                    &directory.ok_or_else(|| denied("no transcript grant"))?,
                    &id,
                )
            });
            let Ok(Ok(Ok(writer))) = timeout(DRAIN, open).await else {
                result.error_code = Some("TRANSCRIPT_REJECTED");
                result.recording_error = true;
                return Ok(Execution::unlaunched(
                    effective,
                    Status::Failed,
                    Some(result),
                ));
            };
            recorder = Some(writer);
            result.transcript = options.transcript.clone().map(|id| Transcript {
                id,
                complete: false,
            });
        }
        if cancel
            .as_mut()
            .is_some_and(|c| !matches!(c.try_recv(), Err(oneshot::error::TryRecvError::Empty)))
        {
            return Ok(Execution::unlaunched(
                effective,
                Status::Cancelled,
                Some(result),
            ));
        }
        if Instant::now() >= deadline {
            return Ok(Execution::unlaunched(
                effective,
                Status::TimedOut,
                Some(result),
            ));
        }
        let Ok((mut child, init)) = self.spawn(&launch, &effective, true).await else {
            result.error_code = Some("LAUNCH_FAILED");
            return Ok(Execution::unlaunched(
                effective,
                Status::Failed,
                Some(result),
            ));
        };
        result.launched = true;
        let recording = recorder.as_ref().map(Recorder::sink);
        let stderr = tokio::spawn(drain(child.stderr.take().unwrap(), recording.clone(), 3));
        let mut peer = Conversation {
            input: child.stdin.take().unwrap(),
            output: BufReader::with_capacity(8192, child.stdout.take().unwrap()),
            options,
            writable: effective.writable,
            session: None,
            result,
            recording,
            answer,
            frame_limit: MAX_FRAME + 6 * budget,
        };
        let mut status = tokio::select! {
            biased;
            ()=cancelled(cancel)=> Status::Cancelled,
            ()=sleep_until(deadline)=>Status::TimedOut,
            ()=async { recorder.as_mut().unwrap().failed().await }, if recorder.is_some() => {
                peer.result.recording_error = true;
                Status::Failed
            }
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
        let reaped = reap(&mut child, init).await;
        drop(peer.input);
        let pipes = timeout(DRAIN, async {
            tokio::join!(drain(peer.output, peer.recording, 2), stderr)
        })
        .await;
        let drained = reaped.is_ok() && matches!(pipes, Ok((Ok(()), Ok(Ok(())))));
        let mut result = peer.result;
        result.cleanup_error = !drained;
        if let Some(writer) = recorder {
            let complete = writer.finish(drained).await.is_ok() && drained;
            result.transcript.as_mut().unwrap().complete = complete;
            result.recording_error |= !complete;
        }
        if result.cleanup_error || result.recording_error {
            result.error_code.get_or_insert(if result.recording_error {
                "RECORDING_FAILED"
            } else {
                "TEARDOWN_FAILED"
            });
            if status == Status::Completed {
                status = Status::Failed;
            }
        }
        Ok(Execution {
            report: Report {
                effective,
                status,
                exit_code: reaped.ok().flatten(),
                stdout_truncated: false,
                stderr_truncated: false,
                proof: None,
                agent: Some(result),
            },
            stdout: vec![],
            stderr: vec![],
        })
    }
}
