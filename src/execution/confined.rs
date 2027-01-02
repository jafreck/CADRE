//! Process orchestration shared by command and ACP drivers.
mod acp;
mod command_log;
#[path = "linux/grants.rs"]
mod grants;
#[path = "linux.rs"]
mod platform;
mod policy;
mod services;
mod settlement;
#[path = "linux/socket.rs"]
mod socket;
#[path = "linux/storage.rs"]
mod storage;
mod transcript;
use super::{
    AgentOutcome, CAPTURE, CommandLog, DEFAULT_RESULT_BYTES, Effective, Execution, Launch, Policy,
    Proof, Report, Service, Status, agent,
};
use platform::{Role, Startup};
use services::Group;
pub(crate) use settlement::capture;
use settlement::drain;
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::time::Duration;
use tokio::sync::oneshot;

const DRAIN: Duration = Duration::from_secs(2);

pub struct Sandbox {
    root: File,
    tool: Option<File>,
    inputs: BTreeMap<String, File>,
    toolchains: BTreeMap<String, File>,
    logs: Option<File>,
    command_logs: Option<File>,
    policy: Policy,
}

fn denied(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason)
}

impl Sandbox {
    pub async fn verify(&self) -> io::Result<Report> {
        self.verify_with_timeout(5000, None).await
    }

    pub(crate) async fn verify_with_timeout(
        &self,
        timeout_ms: u32,
        cancel: Option<oneshot::Receiver<()>>,
    ) -> io::Result<Report> {
        let mut probe = platform::probe();
        probe.network = Some(false);
        probe.timeout_ms = Some(timeout_ms);
        let mut result = self.exec(probe, cancel).await?;
        if result.report.status != Status::Completed {
            return Err(denied(platform::PROBE_FAILED));
        }
        let proof: Proof = serde_json::from_slice(&result.stdout)?;
        if !proof.network_denied
            || !proof.protected_write_denied
            || proof.workspace_writable != result.report.effective.writable
        {
            return Err(denied("effective policy did not match enforcement"));
        }
        result.report.proof = Some(proof);
        Ok(result.report)
    }

    pub async fn exec(
        &self,
        launch: Launch,
        cancel: Option<oneshot::Receiver<()>>,
    ) -> io::Result<Execution> {
        let effective = self.resolve(&launch)?;
        let mut group = Group::new(&effective, cancel);
        if let Some(status) = group.pending() {
            return Ok(Execution::unlaunched(effective, status, None));
        }
        let result = self.run_command(launch, effective, &mut group).await;
        // A launch or recording error must not drop a sibling's reaping future.
        let service_error = group.finish().await;
        let mut execution = result?;
        execution.report.service_error = service_error;
        if service_error.is_some() && execution.report.status == Status::Completed {
            execution.report.status = Status::Failed;
        }
        Ok(execution)
    }

    async fn run_command(
        &self,
        launch: Launch,
        effective: Effective,
        group: &mut Group,
    ) -> io::Result<Execution> {
        let mut recorder = match launch.log.as_deref() {
            Some(id) => {
                let directory = self
                    .command_logs
                    .as_ref()
                    .ok_or_else(|| denied("no command log grant"))?;
                Some(command_log::open(directory, id).await?)
            }
            None => None,
        };
        if let Err(status) = group.start(self, &effective).await {
            return Ok(Execution::unlaunched(effective, status, None));
        }
        let mut process = match self
            .spawn(&launch, &effective, Role::Command, group)
            .await?
        {
            Startup::Interrupted(status) => {
                return Ok(Execution::unlaunched(effective, status, None));
            }
            Startup::Running(process) => process,
        };
        let sink = recorder.as_ref().map(transcript::Recorder::sink);
        let stdout = tokio::spawn(drain(
            process.child.stdout.take().unwrap(),
            sink.clone(),
            2,
            CAPTURE,
        ));
        let stderr = tokio::spawn(drain(
            process.child.stderr.take().unwrap(),
            sink,
            3,
            CAPTURE,
        ));
        let status = tokio::select! {
            biased;
            status = group.interrupted() => status,
            () = async { recorder.as_mut().unwrap().failed().await }, if recorder.is_some() => Status::Failed,
            exit = process.child.wait() => if exit.is_ok_and(|code| code.success()) {Status::Completed} else {Status::Failed},
        };
        group.stop();
        let settled = process.settle(stdout, stderr).await;
        let log = if let Some(writer) = recorder {
            Some(CommandLog {
                id: launch.log.unwrap(),
                complete: writer.finish(settled.recorded()).await.is_ok(),
            })
        } else {
            None
        };
        Ok(settled.execution(effective, status, None, log))
    }
}
