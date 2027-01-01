//! Opt-in live agent smoke tests gated by `CADRE_LIVE_AGENTS=1`.
//!
//! Skipped cleanly in default CI and offline test runs.

use std::sync::Arc;
use std::time::Duration;

use cadre_agent::{
    AgentEvent, AgentRequest, AgentRunner, AgentRunnerOptions, AntigravityProfileOptions,
    ClaudeAdapterOptions, ClaudeStreamJsonAdapter, CopilotProfileOptions, DeepSeekProfileOptions,
    antigravity, copilot, deepseek,
};
use cadre_sandbox::{Sandbox, SandboxMode, SandboxOptions, TimeoutPolicy};

fn live_enabled() -> bool {
    std::env::var("CADRE_LIVE_AGENTS").as_deref() == Ok("1")
}

#[tokio::test]
async fn live_agent_smoke_when_enabled() {
    if !live_enabled() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let sandbox = Arc::new(
        Sandbox::new(SandboxOptions::new(dir.path().join("scratch")).mode(SandboxMode::Auto))
            .unwrap(),
    );

    let candidates: Vec<(&str, Arc<dyn cadre_agent::AgentAdapter>)> = vec![
        (
            "copilot",
            Arc::new(copilot(CopilotProfileOptions::default())),
        ),
        (
            "antigravity",
            Arc::new(antigravity(AntigravityProfileOptions::default())),
        ),
        (
            "deepseek",
            Arc::new(deepseek(DeepSeekProfileOptions::default())),
        ),
        (
            "claude",
            Arc::new(ClaudeStreamJsonAdapter::new(ClaudeAdapterOptions::default())),
        ),
    ];

    for (name, adapter) in candidates {
        let runner =
            AgentRunner::new(AgentRunnerOptions::single(adapter, Arc::clone(&sandbox))).unwrap();
        let mut req = AgentRequest::new("Reply with exactly: OK", &work_dir);
        req.timeout = Some(TimeoutPolicy {
            total: Some(Duration::from_secs(60)),
            inactivity: None,
            progress: None,
        });
        let resp = runner.run::<fn(AgentEvent)>(req, None, None).await;
        eprintln!(
            "[live-smoke] {name}: {:?}",
            resp.as_ref().map(|r| (r.ok, r.status, &r.model))
        );
    }
}
