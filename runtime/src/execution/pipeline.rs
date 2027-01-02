//! Turn an authorized request into a launch, then own its process tree until settlement.
use super::grants::{below, selected};
use super::services::Group;
use super::socket::Socket;
use super::{DRAIN, Effective, Launch, Sandbox, Status, denied, platform};
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::oneshot;

pub(super) enum Role {
    Agent,
    Command,
    Service(Arc<Socket>),
}

pub(super) enum Startup {
    Interrupted(Status),
    Running(Box<Process>),
}

pub(super) struct Process {
    pub(super) child: platform::Child,
    pub(super) pid: u32,
    pub(super) guard: platform::Guard,
    pub(super) cwd: PathBuf,
    #[cfg(not(target_os = "linux"))]
    pub(super) staging: super::staging::Staging,
}

impl Process {
    pub(super) async fn reap(mut self, stage: &mut &'static str) -> io::Result<Option<i32>> {
        let status = tokio::time::timeout(DRAIN, self.guard.stop(&mut self.child, stage)).await??;
        #[cfg(not(target_os = "linux"))]
        {
            *stage = "finishStaging";
            tokio::task::spawn_blocking(move || self.staging.finish(&self.cwd)).await??;
        }
        Ok(status)
    }
}

// The backend sees only the selected handles, never the session policy.
pub(super) struct Plan {
    pub(super) work: File,
    pub(super) files: Vec<(File, PathBuf)>,
    pub(super) sockets: Vec<Arc<Socket>>,
    pub(super) server: bool,
    pub(super) interactive: bool,
    pub(super) writable: bool,
    pub(super) scratch: bool,
    pub(super) network: bool,
    pub(super) program: PathBuf,
    pub(super) args: Vec<String>,
    pub(super) environment: BTreeMap<String, String>,
}

pub(super) fn text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| denied("non-Unicode sandbox path"))
}

impl Plan {
    pub(super) fn set_paths(
        &mut self,
        base: &Path,
        work: &Path,
        candidate: &Path,
    ) -> io::Result<()> {
        let paths = self
            .files
            .iter()
            .filter(|(_, dest)| dest.starts_with("tools"))
            .map(|(_, dest)| base.join(dest).join("bin"))
            .chain(platform::runtime_paths()?);
        let path = std::env::join_paths(paths).map_err(io::Error::other)?;
        self.program = base.join(&self.program);
        let env = &mut self.environment;
        for (key, value) in [
            ("HOME", base.join("home")),
            ("TMPDIR", base.join("tmp")),
            ("PATH", path.into()),
            ("CADRE_WORK", work.to_owned()),
            ("CADRE_CANDIDATE", candidate.to_owned()),
            ("CADRE_INPUTS", base.join("inputs")),
            ("CADRE_TOOLS", base.join("tools")),
            ("CADRE_EVIDENCE", base.join("evidence")),
        ] {
            env.insert(key.into(), text(&value)?.into());
        }
        for socket in &self.sockets {
            env.insert(
                format!("CADRE_SERVICE_{}", socket.name),
                text(&socket.endpoint())?.into(),
            );
        }
        Ok(())
    }
}

impl Sandbox {
    fn plan(
        &self,
        launch: Launch,
        effective: &Effective,
        role: Role,
        group: &Group,
    ) -> io::Result<Plan> {
        let interactive = matches!(role, Role::Agent);
        if interactive
            && (effective.scratch || launch.log.is_some() || !effective.services.is_empty())
        {
            return Err(denied(
                "scratch, command logs and services are command-only",
            ));
        }
        let (sockets, server) = match role {
            Role::Service(socket) => (vec![socket], true),
            Role::Command => (group.sockets.clone(), false),
            Role::Agent => (vec![], false),
        };
        let root = selected(&self.root, &self.policy.root)?;
        let work = below(&root, &effective.directory)?;
        if !work.metadata()?.is_dir() {
            return Err(denied("expected working directory"));
        }
        let mut files = Vec::new();
        for name in &effective.toolchains {
            let dir = selected(&self.toolchains[name], &self.policy.toolchains[name])?;
            files.push((dir, Path::new("tools").join(name)));
        }
        for name in &effective.inputs {
            let file = selected(&self.inputs[name], &self.policy.inputs[name])?;
            files.push((file, Path::new("inputs").join(name)));
        }
        for id in &effective.evidence {
            for (file, stream) in self.evidence(id)? {
                files.push((file, Path::new("evidence").join(id).join(stream)));
            }
        }
        let mut environment = BTreeMap::new();
        let program = if let Some(grant) = self.tool(&launch.program)? {
            environment.clone_from(&grant.environment);
            let tool = selected(&self.tools[&grant.executable], &grant.executable)?;
            #[cfg(target_os = "macos")]
            {
                super::grants::path(&tool)?
            }
            #[cfg(not(target_os = "macos"))]
            {
                let dest = PathBuf::from(format!("tool{}", std::env::consts::EXE_SUFFIX));
                files.push((tool, dest.clone()));
                dest
            }
        } else if let Some(relative) = launch.program.strip_prefix("/tools/") {
            Path::new("tools").join(relative)
        } else {
            #[cfg(windows)]
            let program = super::grants::windows_program(
                &crate::windows::system()?,
                Path::new(&launch.program),
            )?;
            #[cfg(unix)]
            let program = launch.program.into();
            program
        };
        Ok(Plan {
            work,
            files,
            sockets,
            server,
            interactive,
            writable: effective.writable,
            scratch: effective.scratch,
            network: effective.network,
            program,
            args: launch.args,
            environment,
        })
    }

    pub(super) async fn spawn(
        &self,
        launch: Launch,
        effective: &Effective,
        role: Role,
        group: &mut Group,
    ) -> io::Result<Startup> {
        if let Some(status) = group.pending() {
            return Ok(Startup::Interrupted(status));
        }
        let plan = self.plan(launch, effective, role, group)?;
        let (staging, stop) = oneshot::channel();
        let mut prepare = std::pin::pin!(platform::prepare(plan, staging));
        // Never detach a staging worker or release the Linux startup gate on
        // cancellation. Finish acquiring ownership, then discard before launch.
        let (ready, interrupted) = tokio::select! {
            biased;
            status = group.interrupted() => {
                drop(stop);
                (prepare.await, Some(status))
            }
            ready = &mut prepare => (ready, group.pending()),
        };
        if let Some(status) = interrupted {
            if let Ok(prepared) = ready {
                prepared.discard().await?;
            }
            return Ok(Startup::Interrupted(status));
        }
        Ok(Startup::Running(Box::new(ready?.launch()?)))
    }
}
