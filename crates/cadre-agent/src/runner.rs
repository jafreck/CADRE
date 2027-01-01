//! Multi-adapter [`AgentRunner`] coordinating pacing, [`RateLimitGate`],
//! local HTTP MCP loopback port extraction, live [`AgentEvent`] streaming,
//! [`CostEstimator`], and [`AgentLogSink`].

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use cadre_sandbox::Sandbox;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use uuid::Uuid;

use crate::cost::CostEstimator;
use crate::error::AgentError;
use crate::log_sink::AgentLogSink;
use crate::rate_limit::{
    RateLimitClock, RateLimitGate, RateLimitGateOptions, RateLimitPolicy, RateLimitSleeper,
    SystemClock, TokioSleeper,
};
use crate::types::{
    AdapterRuntime, AgentAdapter, AgentCancelHandle, AgentErrorDetail, AgentErrorKind, AgentEvent,
    AgentRequest, AgentResponse, AgentRunStatus, PreparedLaunch, extract_mcp_loopback_ports,
};

/// Configuration for [`AgentRunner`].
pub struct AgentRunnerOptions {
    /// Named adapters available to this runner (must be non-empty).
    pub adapters: BTreeMap<String, Arc<dyn AgentAdapter>>,
    /// Default adapter name when `request.adapter` is omitted (defaults to sole adapter when `len == 1`).
    pub default_adapter: Option<String>,
    /// Immutable sandbox used to execute every agent subprocess via `Sandbox::spawn()`.
    pub sandbox: Arc<Sandbox>,
    /// Rate-limit / transport-storm backoff coordination policy.
    pub rate_limit_policy: RateLimitPolicy,
    /// Minimum delay (ms) between consecutive launches (serialized across concurrent callers).
    pub invocation_delay_ms: u64,
    /// Optional live log sink consuming normalized [`AgentEvent`]s.
    pub log_sink: Option<Arc<dyn AgentLogSink>>,
    /// Optional cost estimator used to populate `response.cost_usd` when an adapter omits cost.
    pub cost_estimator: Option<Arc<CostEstimator>>,
    /// Injectable clock for deterministic tests (defaults to [`SystemClock`]).
    pub clock: Arc<dyn RateLimitClock>,
    /// Injectable sleeper for deterministic tests (defaults to [`TokioSleeper`]).
    pub sleeper: Arc<dyn RateLimitSleeper>,
}

impl fmt::Debug for AgentRunnerOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentRunnerOptions")
            .field("adapters", &self.adapters.keys().collect::<Vec<_>>())
            .field("default_adapter", &self.default_adapter)
            .field("confined", &self.sandbox.confined())
            .field("invocation_delay_ms", &self.invocation_delay_ms)
            .field("has_log_sink", &self.log_sink.is_some())
            .field("has_cost_estimator", &self.cost_estimator.is_some())
            .finish_non_exhaustive()
    }
}

impl AgentRunnerOptions {
    /// Build runner options with a single named adapter and sensible defaults.
    pub fn single(adapter: Arc<dyn AgentAdapter>, sandbox: Arc<Sandbox>) -> Self {
        let name = adapter.name().to_owned();
        let mut adapters = BTreeMap::new();
        adapters.insert(name.clone(), adapter);
        Self {
            adapters,
            default_adapter: Some(name),
            sandbox,
            rate_limit_policy: RateLimitPolicy::PerAdapter,
            invocation_delay_ms: 0,
            log_sink: None,
            cost_estimator: None,
            clock: Arc::new(SystemClock),
            sleeper: Arc::new(TokioSleeper),
        }
    }

    /// Build runner options from a map of adapters and sensible defaults.
    pub fn new(adapters: BTreeMap<String, Arc<dyn AgentAdapter>>, sandbox: Arc<Sandbox>) -> Self {
        Self {
            adapters,
            default_adapter: None,
            sandbox,
            rate_limit_policy: RateLimitPolicy::PerAdapter,
            invocation_delay_ms: 0,
            log_sink: None,
            cost_estimator: None,
            clock: Arc::new(SystemClock),
            sleeper: Arc::new(TokioSleeper),
        }
    }
}

/// Active streaming invocation returned by [`AgentRunner::stream`].
///
/// Callers pull live [`AgentEvent`]s via [`Self::next_event`], may cooperatively cancel
/// via [`Self::cancel`], and retrieve the final [`AgentResponse`] via [`Self::finish`].
pub struct AgentEventStream {
    events_rx: mpsc::UnboundedReceiver<AgentEvent>,
    result_rx: Option<oneshot::Receiver<Result<AgentResponse, AgentError>>>,
    cancel_handle: AgentCancelHandle,
    completed: bool,
}

impl Drop for AgentEventStream {
    fn drop(&mut self) {
        if !self.completed {
            self.cancel_handle
                .cancel(Some("AgentEventStream dropped".to_owned()));
        }
    }
}

impl fmt::Debug for AgentEventStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentEventStream")
            .field("cancelled", &self.cancel_handle.is_cancelled())
            .field("completed", &self.completed)
            .finish_non_exhaustive()
    }
}

impl AgentEventStream {
    /// Pull the next live [`AgentEvent`], returning `None` once the invocation closes its stream.
    pub async fn next_event(&mut self) -> Option<AgentEvent> {
        self.events_rx.recv().await
    }

    /// Obtain a cloneable handle for cooperative cancellation.
    pub fn cancel_handle(&self) -> AgentCancelHandle {
        self.cancel_handle.clone()
    }

    /// Trigger cooperative cancellation (sends ACP `session/cancel` before SIGTERM).
    pub fn cancel(&self, reason: Option<String>) {
        self.cancel_handle.cancel(reason);
    }

    /// Await the terminal [`AgentResponse`] after (or without) consuming events.
    ///
    /// If the returned future is dropped mid-await before completion, `self` is dropped
    /// with `completed == false`, cancelling the active invocation automatically.
    pub async fn finish(mut self) -> Result<AgentResponse, AgentError> {
        let Some(rx) = self.result_rx.take() else {
            self.completed = true;
            return Err(AgentError::ProtocolError(
                "AgentEventStream result already consumed".to_owned(),
            ));
        };
        let result = rx.await.map_err(|_| {
            AgentError::ProtocolError("agent runner task terminated unexpectedly".to_owned())
        })?;
        self.completed = true;
        result
    }
}

/// Multi-adapter agent runner coordinating pacing, [`RateLimitGate`], MCP loopback
/// extraction, live [`AgentEvent`] streaming, cost estimation, and logging.
pub struct AgentRunner {
    adapters: BTreeMap<String, Arc<dyn AgentAdapter>>,
    default_adapter: Option<String>,
    sandbox: Arc<Sandbox>,
    shared_gate: Option<Arc<RateLimitGate>>,
    gates: BTreeMap<String, Arc<RateLimitGate>>,
    invocation_delay_ms: u64,
    pacing_next_allowed_ms: Arc<Mutex<u64>>,
    log_sink: Option<Arc<dyn AgentLogSink>>,
    cost_estimator: Option<Arc<CostEstimator>>,
    clock: Arc<dyn RateLimitClock>,
    sleeper: Arc<dyn RateLimitSleeper>,
}

impl fmt::Debug for AgentRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentRunner")
            .field("adapters", &self.adapters.keys().collect::<Vec<_>>())
            .field("default_adapter", &self.default_adapter)
            .field("confined", &self.sandbox.confined())
            .field("invocation_delay_ms", &self.invocation_delay_ms)
            .finish_non_exhaustive()
    }
}

impl AgentRunner {
    /// Construct a new [`AgentRunner`] validating adapter registration and gates.
    pub fn new(options: AgentRunnerOptions) -> Result<Self, AgentError> {
        if options.adapters.is_empty() {
            return Err(AgentError::InvalidConfig(
                "AgentRunner requires at least one adapter".to_owned(),
            ));
        }
        let default_adapter = if let Some(ref name) = options.default_adapter {
            if !options.adapters.contains_key(name) {
                return Err(AgentError::InvalidConfig(format!(
                    "Unknown defaultAdapter \"{name}\""
                )));
            }
            Some(name.clone())
        } else if options.adapters.len() == 1 {
            options.adapters.keys().next().cloned()
        } else {
            None
        };

        let mut shared_gate = None;
        let mut gates = BTreeMap::new();
        match options.rate_limit_policy {
            RateLimitPolicy::Shared(gate) => {
                shared_gate = Some(gate);
            }
            RateLimitPolicy::PerAdapter => {
                for name in options.adapters.keys() {
                    let gate = RateLimitGate::with_clock_and_sleeper(
                        RateLimitGateOptions::default(),
                        Arc::clone(&options.clock),
                        Arc::clone(&options.sleeper),
                    )?;
                    gates.insert(name.clone(), Arc::new(gate));
                }
            }
            RateLimitPolicy::ExplicitMap(map) => {
                gates = map;
            }
            RateLimitPolicy::None => {}
        }

        Ok(Self {
            adapters: options.adapters,
            default_adapter,
            sandbox: options.sandbox,
            shared_gate,
            gates,
            invocation_delay_ms: options.invocation_delay_ms,
            pacing_next_allowed_ms: Arc::new(Mutex::new(0)),
            log_sink: options.log_sink,
            cost_estimator: options.cost_estimator,
            clock: options.clock,
            sleeper: options.sleeper,
        })
    }

    /// Sorted list of registered adapter names.
    pub fn list_adapters(&self) -> Vec<String> {
        self.adapters.keys().cloned().collect()
    }

    /// Resolve a registered adapter by name (or the default adapter).
    pub fn get_adapter(
        &self,
        name: Option<&str>,
    ) -> Result<(String, Arc<dyn AgentAdapter>), AgentError> {
        let resolved = name.or(self.default_adapter.as_deref()).ok_or_else(|| {
            AgentError::InvalidConfig(format!(
                "Multiple adapters registered ({}); specify request.adapter or defaultAdapter",
                self.list_adapters().join(", ")
            ))
        })?;
        let adapter = self.adapters.get(resolved).ok_or_else(|| {
            AgentError::InvalidConfig(format!(
                "Unknown agent adapter \"{resolved}\". Registered: {}",
                self.list_adapters().join(", ")
            ))
        })?;
        Ok((resolved.to_owned(), Arc::clone(adapter)))
    }

    /// Look up the [`RateLimitGate`] associated with `adapter_name` (or the shared gate).
    pub fn rate_limit_gate(&self, adapter_name: Option<&str>) -> Option<Arc<RateLimitGate>> {
        if let Some(ref shared) = self.shared_gate {
            return Some(Arc::clone(shared));
        }
        let key = adapter_name.or(self.default_adapter.as_deref())?;
        self.gates.get(key).cloned()
    }

    /// Access the underlying immutable [`Sandbox`].
    pub fn sandbox(&self) -> &Arc<Sandbox> {
        &self.sandbox
    }

    /// Inspect launch metadata (command, args, loopback ports, env, scratch files)
    /// for `request` without spawning a subprocess.
    pub async fn prepare_launch(
        &self,
        request: &AgentRequest,
    ) -> Result<PreparedLaunch, AgentError> {
        let (_key, adapter) = self.get_adapter(request.adapter.as_deref())?;
        adapter
            .prepare_launch(request, self.sandbox.confined())
            .await
    }

    /// Launch `request` asynchronously and return a pull-based [`AgentEventStream`].
    #[tracing::instrument(
        name = "agent.runner.stream",
        skip(self, request, cancel_handle),
        fields(adapter = ?request.adapter, cwd = %request.cwd.display())
    )]
    pub fn stream(
        &self,
        request: AgentRequest,
        cancel_handle: Option<AgentCancelHandle>,
    ) -> Result<AgentEventStream, AgentError> {
        let (adapter_key, adapter) = self.get_adapter(request.adapter.as_deref())?;
        let gate = self.rate_limit_gate(Some(&adapter_key));
        let (cancel_handle, cancel_rx) = match cancel_handle {
            Some(handle) => {
                let rx = handle.subscribe();
                (handle, rx)
            }
            None => AgentCancelHandle::new(),
        };

        let (public_events_tx, public_events_rx) = mpsc::unbounded_channel();
        let (result_tx, result_rx) = oneshot::channel();

        let sandbox = Arc::clone(&self.sandbox);
        let log_sink = self.log_sink.clone();
        let cost_estimator = self.cost_estimator.clone();
        let invocation_delay_ms = self.invocation_delay_ms;
        let pacing_next_allowed_ms = Arc::clone(&self.pacing_next_allowed_ms);
        let clock = Arc::clone(&self.clock);
        let sleeper = Arc::clone(&self.sleeper);

        tokio::spawn(async move {
            let outcome = execute_invocation(
                adapter_key,
                adapter,
                sandbox,
                gate,
                invocation_delay_ms,
                pacing_next_allowed_ms,
                clock,
                sleeper,
                log_sink,
                cost_estimator,
                request,
                public_events_tx,
                cancel_rx,
            )
            .await;
            let _ = result_tx.send(outcome);
        });

        Ok(AgentEventStream {
            events_rx: public_events_rx,
            result_rx: Some(result_rx),
            cancel_handle,
            completed: false,
        })
    }

    /// Execute `request` to completion, optionally invoking `on_event` for each live [`AgentEvent`].
    #[tracing::instrument(
        name = "agent.runner.run",
        skip(self, request, cancel_handle, on_event),
        fields(adapter = ?request.adapter, cwd = %request.cwd.display())
    )]
    pub async fn run<F>(
        &self,
        request: AgentRequest,
        cancel_handle: Option<AgentCancelHandle>,
        mut on_event: Option<F>,
    ) -> Result<AgentResponse, AgentError>
    where
        F: FnMut(AgentEvent),
    {
        let mut stream = self.stream(request, cancel_handle)?;
        while let Some(ev) = stream.next_event().await {
            if let Some(ref mut cb) = on_event {
                cb(ev);
            }
        }
        stream.finish().await
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn execute_invocation(
    adapter_key: String,
    adapter: Arc<dyn AgentAdapter>,
    sandbox: Arc<Sandbox>,
    gate: Option<Arc<RateLimitGate>>,
    invocation_delay_ms: u64,
    pacing_next_allowed_ms: Arc<Mutex<u64>>,
    clock: Arc<dyn RateLimitClock>,
    sleeper: Arc<dyn RateLimitSleeper>,
    log_sink: Option<Arc<dyn AgentLogSink>>,
    cost_estimator: Option<Arc<CostEstimator>>,
    request: AgentRequest,
    public_events_tx: mpsc::UnboundedSender<AgentEvent>,
    cancel_rx: watch::Receiver<Option<String>>,
) -> Result<AgentResponse, AgentError> {
    let wait_started = clock.now_ms();
    let queue_delay_ms = match await_launch_gate(
        gate.as_deref(),
        invocation_delay_ms,
        &pacing_next_allowed_ms,
        clock.as_ref(),
        sleeper.as_ref(),
        &cancel_rx,
    )
    .await
    {
        Ok(waited) => waited,
        Err(AgentError::Cancelled(reason)) => {
            let elapsed = clock.now_ms().saturating_sub(wait_started);
            return Ok(AgentResponse {
                ok: false,
                status: AgentRunStatus::Cancelled,
                adapter: adapter.name().to_owned(),
                model: None,
                text: String::new(),
                exit_code: Some(130),
                duration_ms: 0,
                queue_delay_ms: (elapsed > 0).then_some(elapsed),
                timeout_axis: None,
                usage: None,
                cost_usd: None,
                tool_calls: Vec::new(),
                error: Some(AgentErrorDetail {
                    message: reason,
                    kind: AgentErrorKind::Unknown,
                    retry_after_ms: None,
                    code: Some("AGENT_CANCELLED".to_owned()),
                }),
                stderr: String::new(),
                raw_stdout: None,
                provider_meta: None,
            });
        }
        Err(other) => return Err(other),
    };

    let invocation_id = request
        .invocation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || {
                let short = &Uuid::new_v4().to_string()[..8];
                format!("{adapter_key}-{short}")
            },
            str::to_owned,
        );

    let log_handle = match log_sink {
        Some(ref sink) => Some(sink.start(&invocation_id, adapter.name(), &request).await),
        None => None,
    };

    let (adapter_events_tx, mut adapter_events_rx) = mpsc::unbounded_channel();
    let mcp_loopback_ports = extract_mcp_loopback_ports(&request.mcp_servers);

    let log_handle_arc: Option<Arc<dyn crate::log_sink::AgentLogHandle>> =
        log_handle.map(Arc::from);
    let log_for_pump = log_handle_arc.clone();
    let event_pump = tokio::spawn(async move {
        while let Some(ev) = adapter_events_rx.recv().await {
            if let Some(ref handle) = log_for_pump {
                handle.on_event(&ev).await;
            }
            let _ = public_events_tx.send(ev);
        }
    });

    let runtime = AdapterRuntime {
        sandbox,
        mcp_loopback_ports,
        events: adapter_events_tx,
        cancel_rx,
    };

    let invoke_res = adapter.invoke(&request, runtime).await;
    // AdapterRuntime (and adapter_events_tx) is dropped here; wait for all events to flush.
    let _ = event_pump.await;

    match invoke_res {
        Ok(mut response) => {
            if queue_delay_ms > 0 {
                response.queue_delay_ms = Some(queue_delay_ms);
            }
            if response.cost_usd.is_none()
                && let Some(ref estimator) = cost_estimator
                && let Some(ref usage) = response.usage
            {
                let est = estimator.estimate_usage(usage);
                response.cost_usd = Some(est.total_cost);
            }

            if let Some(ref g) = gate {
                if response.ok {
                    g.record_success();
                } else if let Some(ref err) = response.error {
                    match err.kind {
                        AgentErrorKind::RateLimit => {
                            g.record_rate_limit(err.retry_after_ms);
                        }
                        AgentErrorKind::Transport => {
                            g.record_transport_failure(err.retry_after_ms);
                        }
                        _ => {}
                    }
                }
            }

            if let Some(ref handle) = log_handle_arc {
                handle.close(Some(&response), None).await;
            }
            Ok(response)
        }
        Err(err) => {
            if let Some(ref handle) = log_handle_arc {
                let err_str = err.to_string();
                handle.close(None, Some(&err_str)).await;
            }
            Err(err)
        }
    }
}

async fn await_launch_gate(
    gate: Option<&RateLimitGate>,
    invocation_delay_ms: u64,
    pacing_next_allowed_ms: &Mutex<u64>,
    clock: &dyn RateLimitClock,
    sleeper: &dyn RateLimitSleeper,
    cancel_rx: &watch::Receiver<Option<String>>,
) -> Result<u64, AgentError> {
    if let Some(reason) = cancel_rx.borrow().clone() {
        return Err(AgentError::Cancelled(reason));
    }

    let mut waited_ms: u64 = 0;
    if let Some(g) = gate {
        waited_ms = waited_ms.saturating_add(g.wait_if_paused(Some(cancel_rx.clone())).await?);
    }

    if invocation_delay_ms > 0 {
        let mut next_allowed = pacing_next_allowed_ms.lock().await;
        if let Some(reason) = cancel_rx.borrow().clone() {
            return Err(AgentError::Cancelled(reason));
        }
        let now = clock.now_ms();
        let wait_ms = next_allowed.saturating_sub(now);
        if wait_ms > 0 {
            sleeper.sleep(wait_ms, Some(cancel_rx.clone())).await?;
            waited_ms = waited_ms.saturating_add(wait_ms);
        }
        *next_allowed = clock.now_ms().saturating_add(invocation_delay_ms);
        drop(next_allowed);

        if let Some(g) = gate {
            waited_ms = waited_ms.saturating_add(g.wait_if_paused(Some(cancel_rx.clone())).await?);
        }
    }

    Ok(waited_ms)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use cadre_sandbox::{SandboxMode, SandboxOptions};

    use super::*;
    use crate::types::{McpServerSpec, TokenUsage};

    #[derive(Debug)]
    struct MockClock(Arc<AtomicU64>);
    impl RateLimitClock for MockClock {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[derive(Debug)]
    struct MockSleeper(Arc<AtomicU64>);
    impl RateLimitSleeper for MockSleeper {
        fn sleep(
            &self,
            duration_ms: u64,
            cancel_rx: Option<watch::Receiver<Option<String>>>,
        ) -> crate::types::BoxAgentFuture<'_, Result<(), AgentError>> {
            Box::pin(async move {
                if let Some(rx) = cancel_rx
                    && let Some(reason) = rx.borrow().clone()
                {
                    return Err(AgentError::Cancelled(reason));
                }
                self.0.fetch_add(duration_ms, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    #[derive(Debug)]
    struct StubAdapter {
        name: String,
        fail_rate_limit: bool,
    }

    impl AgentAdapter for StubAdapter {
        fn name(&self) -> &str {
            &self.name
        }

        fn prepare_launch<'a>(
            &'a self,
            request: &'a AgentRequest,
            _confined: bool,
        ) -> crate::types::BoxAgentFuture<'a, Result<PreparedLaunch, AgentError>> {
            Box::pin(async move {
                Ok(PreparedLaunch {
                    adapter: self.name.clone(),
                    command: "stub".into(),
                    args: vec![],
                    cwd: request.cwd.clone(),
                    allowed_loopback_ports: extract_mcp_loopback_ports(&request.mcp_servers),
                    allow_local_loopback: false,
                    env: BTreeMap::new(),
                    writable_roots: None,
                    readable_roots: vec![],
                    scratch_files: vec![],
                    timeout: None,
                })
            })
        }

        fn invoke<'a>(
            &'a self,
            _request: &'a AgentRequest,
            runtime: AdapterRuntime,
        ) -> crate::types::BoxAgentFuture<'a, Result<AgentResponse, AgentError>> {
            Box::pin(async move {
                assert_eq!(runtime.mcp_loopback_ports, vec![4321]);
                runtime.emit(AgentEvent::Text {
                    text: "hello".into(),
                    delta: Some(true),
                    message_id: None,
                });
                if self.fail_rate_limit {
                    Ok(AgentResponse {
                        ok: false,
                        status: AgentRunStatus::Failed,
                        adapter: self.name.clone(),
                        model: Some("gpt-5".into()),
                        text: String::new(),
                        exit_code: Some(1),
                        duration_ms: 5,
                        queue_delay_ms: None,
                        timeout_axis: None,
                        usage: None,
                        cost_usd: None,
                        tool_calls: vec![],
                        error: Some(AgentErrorDetail {
                            message: "429 too many requests".into(),
                            kind: AgentErrorKind::RateLimit,
                            retry_after_ms: Some(1_500),
                            code: Some("AGENT_RATE_LIMITED".into()),
                        }),
                        stderr: "429".into(),
                        raw_stdout: None,
                        provider_meta: None,
                    })
                } else {
                    Ok(AgentResponse {
                        ok: true,
                        status: AgentRunStatus::Completed,
                        adapter: self.name.clone(),
                        model: Some("gpt-5".into()),
                        text: "hello".into(),
                        exit_code: Some(0),
                        duration_ms: 5,
                        queue_delay_ms: None,
                        timeout_axis: None,
                        usage: Some(TokenUsage {
                            input: 1_000,
                            output: 1_000,
                            total: 2_000,
                            model: "gpt-5".into(),
                            ..TokenUsage::default()
                        }),
                        cost_usd: None,
                        tool_calls: vec![],
                        error: None,
                        stderr: String::new(),
                        raw_stdout: None,
                        provider_meta: None,
                    })
                }
            })
        }
    }

    #[tokio::test]
    async fn runner_coordinates_pacing_rate_limit_cost_and_mcp_ports() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = Arc::new(
            Sandbox::new(SandboxOptions::new(dir.path()).mode(SandboxMode::Disabled)).unwrap(),
        );
        let clock_val = Arc::new(AtomicU64::new(10_000));
        let mut adapters: BTreeMap<String, Arc<dyn AgentAdapter>> = BTreeMap::new();
        adapters.insert(
            "ok".into(),
            Arc::new(StubAdapter {
                name: "ok".into(),
                fail_rate_limit: false,
            }),
        );
        adapters.insert(
            "rl".into(),
            Arc::new(StubAdapter {
                name: "rl".into(),
                fail_rate_limit: true,
            }),
        );

        let shared_gate = Arc::new(
            RateLimitGate::with_clock_and_sleeper(
                RateLimitGateOptions::default(),
                Arc::new(MockClock(Arc::clone(&clock_val))),
                Arc::new(MockSleeper(Arc::clone(&clock_val))),
            )
            .unwrap(),
        );

        let mut opts = AgentRunnerOptions::new(adapters, sandbox);
        opts.default_adapter = Some("ok".into());
        opts.rate_limit_policy = RateLimitPolicy::Shared(Arc::clone(&shared_gate));
        opts.invocation_delay_ms = 250;
        opts.cost_estimator = Some(Arc::new(CostEstimator::default()));
        opts.clock = Arc::new(MockClock(Arc::clone(&clock_val)));
        opts.sleeper = Arc::new(MockSleeper(Arc::clone(&clock_val)));

        let runner = AgentRunner::new(opts).unwrap();

        let mut req1 = AgentRequest::new("hi", dir.path());
        req1.adapter = Some("rl".into());
        req1.mcp_servers.insert(
            "verify".into(),
            McpServerSpec::Http {
                url: "http://127.0.0.1:4321/mcp".into(),
                headers: BTreeMap::new(),
            },
        );
        let resp1 = runner
            .run::<fn(AgentEvent)>(req1, None, None)
            .await
            .unwrap();
        assert!(!resp1.ok);
        assert!(shared_gate.is_paused());
        assert_eq!(shared_gate.remaining_pause_ms(), 1_500);

        // Next call waits for the 1500ms rate-limit pause, succeeds, resets gate, and estimates cost!
        let mut req2 = AgentRequest::new("hi2", dir.path());
        req2.mcp_servers.insert(
            "verify".into(),
            McpServerSpec::Http {
                url: "http://127.0.0.1:4321/mcp".into(),
                headers: BTreeMap::new(),
            },
        );
        let mut seen = Vec::new();
        let resp2 = runner
            .run(req2, None, Some(|ev: AgentEvent| seen.push(ev)))
            .await
            .unwrap();
        assert!(resp2.ok);
        assert_eq!(resp2.queue_delay_ms, Some(1_500));
        assert!(resp2.cost_usd.unwrap() > 0.0);
        assert_eq!(seen.len(), 1);
        assert_eq!(shared_gate.state().consecutive_rate_limits, 0);
    }
}
