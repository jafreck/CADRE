//! Execution boundary shared by commands and ACP.
mod agent;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[path = "execution/confined.rs"]
mod driver;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[path = "execution/unsupported.rs"]
mod driver;
mod request;
pub use agent::{Agent, AgentOutcome, AgentOutput, OutputRequest, Transcript, Usage};
pub use driver::Sandbox;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) use driver::capture;
pub use request::{Effective, Launch, Policy, Service, Tool};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Whether the build includes a confinement backend. `verify` checks the host.
pub const CONFINEMENT_SUPPORTED: bool =
    cfg!(any(target_os = "linux", target_os = "macos", windows));
pub const CAPTURE: usize = 65536;
pub const DEFAULT_RESULT_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const DEFAULT_TIMEOUT_MS: u32 = 30_000;
pub(crate) const MAX_TIMEOUT_MS: u32 = 3_600_000;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Proof {
    pub workspace_writable: bool,
    pub protected_write_denied: bool,
    pub network_denied: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub effective: Effective,
    pub status: Status,
    pub exit_code: Option<i32>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub proof: Option<Proof>,
    pub agent: Option<AgentOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<CommandLog>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandLog {
    pub id: String,
    pub complete: bool,
}

#[derive(Debug)]
pub struct Execution {
    pub report: Report,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Report {
    fn new(effective: Effective, mut status: Status, agent: Option<AgentOutcome>) -> Self {
        if status == Status::Completed
            && agent
                .as_ref()
                .is_some_and(|agent| agent.error_code.is_some())
        {
            status = Status::Failed;
        }
        Self {
            effective,
            status,
            agent,
            exit_code: None,
            stdout_truncated: false,
            stderr_truncated: false,
            proof: None,
            log: None,
            service_error: None,
            diagnostic: None,
        }
    }
}

impl Execution {
    pub fn unlaunched(effective: Effective, status: Status, agent: Option<AgentOutcome>) -> Self {
        Self {
            report: Report::new(effective, status, agent),
            stdout: vec![],
            stderr: vec![],
        }
    }
}
