//! Native operations use the same admission, invocation and lease checks as graph work.
use crate::{Client, Context, Error, Graph, Result, Session, Task};
use cadre_runtime::session::{Command, Response};
use cadre_runtime::workspace::Operation;
use serde::Deserialize;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::{Arc, OnceLock, Weak};

pub use cadre_runtime::execution::{
    Agent, AgentOutcome, AgentOutput, CONFINEMENT_SUPPORTED, CommandLog, Effective, Execution,
    Launch, OutputRequest, Policy, Proof, Report, Service, SettlementError, Status, Tool,
    Transcript, Usage,
};
pub use cadre_runtime::schema::Schema;
pub use cadre_runtime::session::PolicyCheck;
pub use cadre_runtime::workspace::{Changes, Info};
pub use cadre_runtime::{CommandSettlement, Verification};

/// One atomic verification submission. Advisory indices count commands first,
/// then policy checks, starting at zero.
#[derive(Default)]
pub struct CheckGroup {
    pub commands: Vec<Launch>,
    pub policies: Vec<PolicyCheck>,
    pub advisory: Vec<u8>,
}

impl From<Vec<Launch>> for CheckGroup {
    fn from(commands: Vec<Launch>) -> Self {
        Self {
            commands,
            ..Self::default()
        }
    }
}

impl<const N: usize> From<[Launch; N]> for CheckGroup {
    fn from(commands: [Launch; N]) -> Self {
        Vec::from(commands).into()
    }
}

/// A settled agent call with its complete validated output and capture.
#[derive(Debug, Clone)]
pub struct AgentResult {
    pub execution: Arc<Execution>,
    pub invocation: Option<u32>,
}

/// Execution facts available after teardown, even if the awaiting callback was cancelled.
/// Missing launch or usage information is unknown, not evidence of a refund.
#[derive(Debug)]
pub struct AgentSettlement {
    pub invocation: Option<u32>,
    pub status: Status,
    pub launched: Option<bool>,
    pub error_code: Option<&'static str>,
    pub usage: Usage,
    pub model: Option<String>,
    pub transcript: Option<Transcript>,
    pub recording_error: bool,
    pub cleanup_error: bool,
    pub settlement_errors: Vec<SettlementError>,
}

impl AgentSettlement {
    pub(crate) fn from_reply(invocation: Option<u32>, reply: &Result<crate::Delivery>) -> Self {
        let report = match reply
            .as_ref()
            .ok()
            .and_then(|delivery| delivery.response.as_ref())
        {
            Some(Response::Executed { execution, .. }) => Some(&execution.report),
            _ => None,
        };
        let agent = report.and_then(|report| report.agent.as_ref());
        Self {
            invocation,
            status: report.map_or(Status::Failed, |r| r.status),
            launched: agent.map(|a| a.launched),
            error_code: match reply {
                Err(Error::Runtime { code, .. }) => Some(*code),
                _ => agent.and_then(|a| a.error_code),
            },
            usage: agent.map(|a| a.usage.clone()).unwrap_or_default(),
            model: agent.and_then(|a| a.model.clone()),
            transcript: agent
                .and_then(|a| a.transcript.as_ref())
                .map(|t| Transcript {
                    id: t.id.clone(),
                    complete: t.complete,
                }),
            recording_error: agent.is_some_and(|a| a.recording_error),
            cleanup_error: agent.is_some_and(|a| a.cleanup_error),
            settlement_errors: report
                .map(|r| r.settlement_errors.clone())
                .unwrap_or_default(),
        }
    }
}

pub(crate) type SettlementHook =
    Box<dyn FnOnce(AgentSettlement) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send>;

impl Deref for AgentResult {
    type Target = Execution;

    fn deref(&self) -> &Execution {
        &self.execution
    }
}

impl AgentResult {
    /// No output is requested for an edit-only agent.
    pub fn output(&self) -> Option<&AgentOutput> {
        self.report.agent.as_ref()?.output.as_ref()
    }

    /// Deserialize the portable result, not the diagnostic stdout preview.
    pub fn decode<'a, T: Deserialize<'a>>(&'a self) -> Result<T> {
        match self.output() {
            Some(AgentOutput::Json(value)) => T::deserialize(value),
            Some(AgentOutput::Text(text)) => {
                T::deserialize(serde::de::value::BorrowedStrDeserializer::new(text))
            }
            None => T::deserialize(&serde_json::Value::Null),
        }
        .map_err(|_| Error::Agent(self.execution.clone()))
    }
}

// Only a propagated failure from this invocation can request a retry. The
// engine additionally checks the call count, settlement code and retry budget.
#[derive(Clone, Default)]
pub(crate) struct AgentFailure(Arc<OnceLock<Weak<Execution>>>);

impl AgentFailure {
    pub(crate) fn matches(&self, error: &Error) -> bool {
        matches!(error, Error::Agent(execution)
            if self.0.get().is_some_and(|failure| failure.ptr_eq(&Arc::downgrade(execution))))
    }
}

/// Git workspace operations under a session or an active callback.
pub struct Workspace<'a> {
    client: &'a Client,
    context: Option<&'a Context>,
}

/// Access to one live checkout. Release it explicitly when finished.
pub struct Leased<'a> {
    workspace: Workspace<'a>,
    id: &'a str,
}

/// A callback-scoped lease also permits verification groups.
pub struct LeasedContext<'a> {
    lease: Leased<'a>,
    context: &'a Context,
}

impl<'a> Deref for LeasedContext<'a> {
    type Target = Leased<'a>;

    fn deref(&self) -> &Self::Target {
        &self.lease
    }
}

fn unexpected() -> Error {
    Error::Runtime {
        code: "INVALID_RESPONSE",
        message: "unexpected operation response",
    }
}

impl Session {
    pub fn workspace(&self) -> Workspace<'_> {
        Workspace {
            client: &self.client,
            context: None,
        }
    }

    pub fn use_lease<'a>(&'a self, info: &'a Info) -> Leased<'a> {
        Leased {
            workspace: self.workspace(),
            id: &info.lease_id,
        }
    }

    /// Nonzero exits are reported in `Execution`, not raised as SDK errors.
    pub async fn exec(&self, launch: Launch) -> Result<Execution> {
        self.workspace().exec(launch, None).await
    }

    pub async fn agent(&self, launch: Launch, agent: Agent) -> Result<AgentResult> {
        self.workspace().agent(launch, agent, None, None).await
    }

    /// Await a session-owned write for an admitted call, even on caller cancellation.
    pub async fn agent_with_settlement<F, Fut>(
        &self,
        launch: Launch,
        agent: Agent,
        settle: F,
    ) -> Result<AgentResult>
    where
        F: FnOnce(AgentSettlement) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.workspace()
            .agent(
                launch,
                agent,
                None,
                Some(Box::new(|event| Box::pin(settle(event)))),
            )
            .await
    }

    /// Probe the session's confinement grant.
    pub async fn verify(&self) -> Result<Report> {
        self.workspace().verify(None).await
    }
}

impl Context {
    pub fn workspace(&self) -> Workspace<'_> {
        Workspace {
            client: &self.client,
            context: Some(self),
        }
    }

    pub fn use_lease<'a>(&'a self, info: &'a Info) -> LeasedContext<'a> {
        LeasedContext {
            lease: Leased {
                workspace: self.workspace(),
                id: &info.lease_id,
            },
            context: self,
        }
    }

    /// Execute under the current attempt, preserving failed exit reports.
    pub async fn exec(&self, launch: Launch) -> Result<Execution> {
        self.workspace().exec(launch, None).await
    }

    pub async fn agent(&self, launch: Launch, agent: Agent) -> Result<AgentResult> {
        self.workspace().agent(launch, agent, None, None).await
    }

    /// As [`Session::agent_with_settlement`], with the current invocation's cancellation.
    pub async fn agent_with_settlement<F, Fut>(
        &self,
        launch: Launch,
        agent: Agent,
        settle: F,
    ) -> Result<AgentResult>
    where
        F: FnOnce(AgentSettlement) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.workspace()
            .agent(
                launch,
                agent,
                None,
                Some(Box::new(|event| Box::pin(settle(event)))),
            )
            .await
    }

    pub async fn verify(&self) -> Result<Report> {
        self.workspace().verify(None).await
    }

    /// Submit at most one group per invocation. Ordinary failures are returned
    /// in the report; infrastructure errors retain the report in `Error`.
    pub async fn check(&self, group: impl Into<CheckGroup>) -> Result<Verification> {
        self.check_group(group.into(), None).await
    }

    async fn check_group(
        &self,
        group: CheckGroup,
        lease_id: Option<String>,
    ) -> Result<Verification> {
        let invocation = self.attempt().invocation;
        let response = self
            .client
            .call(Command::Check {
                commands: group.commands,
                policies: group.policies,
                advisory: group.advisory,
                invocation,
                lease_id,
            })
            .await?;
        match response {
            Response::Checked {
                verification,
                invocation: owner,
            } if owner == invocation => {
                if verification.error_code.is_some() {
                    Err(Error::Verification(Arc::new(verification)))
                } else {
                    Ok(verification)
                }
            }
            _ => Err(unexpected()),
        }
    }
}

impl Workspace<'_> {
    fn invocation(&self) -> Option<u32> {
        self.context.map(|ctx| ctx.attempt().invocation)
    }

    async fn execute(&self, command: Command) -> Result<Execution> {
        match self.client.call(command).await? {
            Response::Executed {
                execution,
                invocation,
            } if invocation == self.invocation() => Ok(*execution),
            _ => Err(unexpected()),
        }
    }

    async fn exec(&self, launch: Launch, lease_id: Option<&str>) -> Result<Execution> {
        self.execute(Command::Exec {
            launch,
            invocation: self.invocation(),
            lease_id: lease_id.map(str::to_owned),
        })
        .await
    }

    async fn verify(&self, lease_id: Option<&str>) -> Result<Report> {
        let execution = self
            .execute(Command::Verify {
                invocation: self.invocation(),
                lease_id: lease_id.map(str::to_owned),
            })
            .await?;
        if execution.report.proof.is_none() {
            return Err(unexpected());
        }
        Ok(execution.report)
    }

    async fn agent(
        &self,
        launch: Launch,
        agent: Agent,
        lease_id: Option<&str>,
        settlement: Option<SettlementHook>,
    ) -> Result<AgentResult> {
        let json = agent
            .output
            .as_ref()
            .map(|request| matches!(request, OutputRequest::Json { .. }));
        let transcript = agent.transcript.clone();
        let invocation = self.invocation();
        let response = self
            .client
            .send(
                Command::Agent {
                    launch,
                    agent,
                    invocation,
                    lease_id: lease_id.map(str::to_owned),
                },
                None,
                settlement,
            )
            .await?;
        let execution = match response {
            Response::Executed {
                execution,
                invocation: owner,
            } if owner == invocation => Arc::new(*execution),
            _ => return Err(unexpected()),
        };
        let valid = execution.report.status == Status::Completed
            && execution.report.agent.as_ref().is_some_and(|outcome| {
                outcome
                    .output
                    .as_ref()
                    .map(|value| matches!(value, AgentOutput::Json(_)))
                    == json
                    && transcript.is_none_or(|id| {
                        outcome
                            .transcript
                            .as_ref()
                            .is_some_and(|log| log.complete && log.id == id)
                    })
            });
        if !valid {
            if let Some(ctx) = self.context {
                let _ = ctx.agent_failure.0.set(Arc::downgrade(&execution));
            }
            return Err(Error::Agent(execution));
        }
        Ok(AgentResult {
            execution,
            invocation,
        })
    }

    async fn apply(&self, operation: Operation, lease_id: Option<&str>) -> Result<Info> {
        // Cleanup must remain possible after the acquiring invocation retires.
        let invocation = match operation {
            Operation::Release {} => None,
            _ => self.invocation(),
        };
        let response = self
            .client
            .call(Command::Workspace {
                operation,
                invocation,
                lease_id: lease_id.map(str::to_owned),
            })
            .await?;
        match response {
            Response::Workspace { workspace } => Ok(workspace),
            _ => Err(unexpected()),
        }
    }

    pub async fn checkout(
        &self,
        branch: impl Into<String>,
        base: impl Into<String>,
        base_sha: impl Into<String>,
        expected_head: Option<String>,
    ) -> Result<Info> {
        self.apply(
            Operation::Checkout {
                branch: branch.into(),
                base: base.into(),
                base_sha: base_sha.into(),
                expected_head,
            },
            None,
        )
        .await
    }

    pub async fn private_checkout(
        &self,
        revision: impl Into<String>,
        writable: bool,
    ) -> Result<Info> {
        self.apply(
            Operation::Private {
                revision: revision.into(),
                writable,
            },
            None,
        )
        .await
    }

    pub async fn prune(
        &self,
        branch: impl Into<String>,
        expected_head: impl Into<String>,
    ) -> Result<Info> {
        self.apply(
            Operation::Prune {
                branch: branch.into(),
                expected_head: expected_head.into(),
            },
            None,
        )
        .await
    }
}

impl Leased<'_> {
    pub async fn exec(&self, launch: Launch) -> Result<Execution> {
        self.workspace.exec(launch, Some(self.id)).await
    }

    pub async fn agent(&self, launch: Launch, agent: Agent) -> Result<AgentResult> {
        self.workspace
            .agent(launch, agent, Some(self.id), None)
            .await
    }

    /// As [`Session::agent_with_settlement`], bound to this checkout.
    pub async fn agent_with_settlement<F, Fut>(
        &self,
        launch: Launch,
        agent: Agent,
        settle: F,
    ) -> Result<AgentResult>
    where
        F: FnOnce(AgentSettlement) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.workspace
            .agent(
                launch,
                agent,
                Some(self.id),
                Some(Box::new(|event| Box::pin(settle(event)))),
            )
            .await
    }

    pub async fn verify(&self) -> Result<Report> {
        self.workspace.verify(Some(self.id)).await
    }

    pub async fn inspect(&self) -> Result<Info> {
        self.workspace
            .apply(Operation::Inspect {}, Some(self.id))
            .await
    }

    pub async fn diff(&self) -> Result<Info> {
        self.workspace
            .apply(Operation::Diff {}, Some(self.id))
            .await
    }

    pub async fn status(&self) -> Result<Info> {
        self.workspace
            .apply(Operation::Status {}, Some(self.id))
            .await
    }

    /// Discard staged, unstaged and non-ignored untracked edits without moving HEAD.
    pub async fn discard(&self, expected_head: impl Into<String>) -> Result<Info> {
        self.workspace
            .apply(
                Operation::Discard {
                    expected_head: expected_head.into(),
                },
                Some(self.id),
            )
            .await
    }

    /// Stage all edits and return the Git tree identity without advancing HEAD.
    pub async fn stage(&self, expected_head: impl Into<String>) -> Result<Info> {
        self.workspace
            .apply(
                Operation::Stage {
                    expected_head: expected_head.into(),
                },
                Some(self.id),
            )
            .await
    }

    pub async fn commit(
        &self,
        message: impl Into<String>,
        expected_head: impl Into<String>,
    ) -> Result<Info> {
        self.commit_inner(message.into(), expected_head.into(), None)
            .await
    }

    /// Re-stage all edits and reject a tree different from the recorded intent.
    pub async fn commit_if_tree(
        &self,
        message: impl Into<String>,
        expected_head: impl Into<String>,
        expected_tree: impl Into<String>,
    ) -> Result<Info> {
        self.commit_inner(
            message.into(),
            expected_head.into(),
            Some(expected_tree.into()),
        )
        .await
    }

    async fn commit_inner(
        &self,
        message: String,
        expected_head: String,
        expected_tree: Option<String>,
    ) -> Result<Info> {
        self.workspace
            .apply(
                Operation::Commit {
                    message,
                    expected_head,
                    expected_tree,
                },
                Some(self.id),
            )
            .await
    }

    pub async fn publish(
        &self,
        branch: impl Into<String>,
        expected_head: impl Into<String>,
    ) -> Result<Info> {
        self.workspace
            .apply(
                Operation::Publish {
                    branch: branch.into(),
                    expected_head: expected_head.into(),
                },
                Some(self.id),
            )
            .await
    }

    pub async fn release(&self) -> Result<Info> {
        self.workspace
            .apply(Operation::Release {}, Some(self.id))
            .await
    }
}

impl LeasedContext<'_> {
    pub async fn check(&self, group: impl Into<CheckGroup>) -> Result<Verification> {
        self.context
            .check_group(group.into(), Some(self.id.to_owned()))
            .await
    }
}

impl Graph {
    /// Run a command on each attempt and return its full report, even on nonzero exit.
    pub fn command_task(&mut self, id: impl Into<String>, launch: Launch) -> Task<Execution> {
        self.task(id, move |ctx| {
            let launch = launch.clone();
            async move { ctx.exec(launch).await }
        })
    }

    /// Run an invocation-scoped agent. Retry remains an explicit task option.
    pub fn agent_task(
        &mut self,
        id: impl Into<String>,
        launch: Launch,
        agent: Agent,
    ) -> Task<AgentResult> {
        self.task(id, move |ctx| {
            let (launch, agent) = (launch.clone(), agent.clone());
            async move { ctx.agent(launch, agent).await }
        })
    }
}
