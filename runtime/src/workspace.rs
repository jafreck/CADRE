//! Independently leased Git worktrees. An access guard pins a lease through
//! process settlement; branch locks also cover other processes.
mod git;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "workspace/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "workspace/windows.rs"]
mod platform;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[path = "workspace/unsupported.rs"]
mod platform;

use crate::execution::{Policy, Sandbox};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use platform::token;
use platform::verify_dir;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedRwLockReadGuard, RwLock, oneshot};
use tokio::time::{sleep, timeout};

#[derive(Deserialize, JsonSchema)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Operation {
    Checkout {
        branch: String,
        base: String,
        base_sha: String,
        expected_head: Option<String>,
    },
    Private {
        revision: String,
        writable: bool,
    },
    Commit {
        expected_head: String,
        expected_tree: Option<String>,
        message: String,
    },
    Inspect {},
    Diff {},
    Publish {
        branch: String,
        expected_head: String,
    },
    Release {},
    Prune {
        branch: String,
        expected_head: String,
    },
    Status {},
    Discard {
        expected_head: String,
    },
    Stage {
        expected_head: String,
    },
}

#[derive(Serialize, Debug, Default, JsonSchema)]
pub struct Changes {
    pub staged: Vec<String>,
    pub unstaged: Vec<String>,
    pub untracked: Vec<String>,
}

#[derive(Serialize, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub lease_id: String,
    pub branch: String,
    pub head: String,
    pub base_sha: String,
    pub clean: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<Changes>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staged_tree: Option<String>,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Origin {
    branch: String,
    base: String,
    base_sha: String,
}

impl Origin {
    fn private(base_sha: String) -> Self {
        Self {
            branch: String::new(),
            base: String::new(),
            base_sha,
        }
    }
}

struct CheckoutLock(File);

impl CheckoutLock {
    fn acquire(file: File, busy: &'static str) -> io::Result<Self> {
        file.try_lock().map_err(|_| io::Error::other(busy))?;
        Ok(Self(file))
    }
}

impl Drop for CheckoutLock {
    fn drop(&mut self) {
        // A concurrent fork can retain a duplicate until exec, even with CLOEXEC.
        // Do not make immediate reacquisition depend on that child's scheduling.
        let _ = self.0.unlock();
    }
}

struct Tree {
    path: PathBuf,
    dir: File,
    _lock: CheckoutLock,
    admin: PathBuf,
    metadata: File,
}

struct Lease {
    id: String,
    tree: Tree,
    // Absent for a detached, disposable checkout.
    branch_lock: Option<CheckoutLock>,
    origin: Origin,
    head: String,
    writable: bool,
    sandbox: Arc<Sandbox>,
}

// Keep interrupted adds recoverable by close, independently for each lease.
enum State {
    Vacant,
    Creating {
        path: PathBuf,
        dir: File,
        revision: String,
    },
    Active(Lease),
}

type Registry = HashMap<String, Arc<RwLock<State>>>;

/// Keep this guard, not just the sandbox, until every child has settled.
pub struct Access(OwnedRwLockReadGuard<State, Lease>);

impl Access {
    pub fn sandbox(&self) -> Arc<Sandbox> {
        self.0.sandbox.clone()
    }
}

pub struct Workspace {
    repo: PathBuf,
    policy: Policy,
    root: File,
    common: File,
    leases: Mutex<Option<Registry>>,
}

// Race only lock admission against cancellation. Once Git has started a
// mutation, drain it and settle the lease before releasing any locks.
struct Stop(Option<oneshot::Receiver<()>>);

impl Stop {
    fn check(&mut self) -> io::Result<()> {
        if self.0.as_mut().is_some_and(|signal| {
            !matches!(signal.try_recv(), Err(oneshot::error::TryRecvError::Empty))
        }) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    }

    async fn wait<T>(&mut self, lock: impl Future<Output = T>) -> io::Result<T> {
        let Some(signal) = &mut self.0 else {
            return Ok(lock.await);
        };
        tokio::select! {
            biased;
            _ = signal => Err(io::ErrorKind::Interrupted.into()),
            guard = lock => Ok(guard),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn token() -> io::Result<String> {
    let mut bytes = [0; 24];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn component(branch: &str) -> String {
    // Keep the original simple names, with a disjoint namespace for encoded refs.
    if branch
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        branch.to_owned()
    } else {
        format!(".ref-{}", URL_SAFE_NO_PAD.encode(branch))
    }
}

fn text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::Error::other("invalid path"))
}

fn git_path(path: &Path) -> io::Result<String> {
    let path = text(path)?;
    #[cfg(windows)]
    return Ok(path.trim_start_matches(r"\\?\").replace('\\', "/"));
    #[cfg(not(windows))]
    Ok(path.to_owned())
}

fn directory(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    return crate::windows::open(path);
    #[cfg(not(windows))]
    File::open(path)
}

fn checkout_lock(_repo: &Path, _path: &Path, dir: &File) -> io::Result<CheckoutLock> {
    #[cfg(windows)]
    let lock = {
        verify_dir(_path, dir)?;
        let name = _path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        platform::branch_lock(
            &directory(&_repo.join(".git"))?,
            &format!("cadre-checkout-{}", name.to_string_lossy()),
        )?
    };
    #[cfg(not(windows))]
    let lock = dir.try_clone()?;
    CheckoutLock::acquire(lock, "checkout in use")
}

fn metadata_text(path: &Path) -> io::Result<String> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() > 8192 {
        return Err(io::Error::other("invalid worktree metadata"));
    }
    fs::read_to_string(path)
}

impl Tree {
    fn open(repo: &Path, path: PathBuf, dir: File) -> io::Result<Self> {
        verify_dir(&path, &dir)?;
        let lock = checkout_lock(repo, &path, &dir)?;
        let link = metadata_text(&path.join(".git"))?;
        let admin = PathBuf::from(
            link.strip_prefix("gitdir: ")
                .ok_or_else(|| io::Error::other("not a linked worktree"))?
                .trim_end_matches('\n'),
        );
        if admin.parent() != Some(&repo.join(".git/worktrees")) {
            return Err(io::Error::other("foreign worktree"));
        }
        let metadata = directory(&admin)?;
        let tree = Self {
            path,
            dir,
            _lock: lock,
            admin,
            metadata,
        };
        tree.verify_links()?;
        Ok(tree)
    }

    // Validate both directions before invoking Git, especially worktree remove.
    fn verify_links(&self) -> io::Result<()> {
        verify_dir(&self.path, &self.dir)?;
        verify_dir(&self.admin, &self.metadata)?;
        let link = self.path.join(".git");
        if metadata_text(&link)? != format!("gitdir: {}\n", git_path(&self.admin)?)
            || metadata_text(&self.admin.join("gitdir"))? != format!("{}\n", git_path(&link)?)
            || metadata_text(&self.admin.join("commondir"))? != "../..\n"
        {
            return Err(io::Error::other("invalid worktree links"));
        }
        Ok(())
    }

    fn origin(&self) -> io::Result<Origin> {
        serde_json::from_str(&metadata_text(&self.admin.join("cadre-origin"))?)
            .map_err(io::Error::other)
    }
}

impl Workspace {
    pub fn new(repo: PathBuf, policy: Policy) -> io::Result<Self> {
        if !crate::execution::CONFINEMENT_SUPPORTED {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Git workspaces require platform confinement",
            ));
        }
        #[cfg(windows)]
        let (repo, policy) = (
            crate::windows::canonical(&repo)?,
            platform::normalize(policy)?,
        );
        if !policy.writable
            || !policy.root.is_absolute()
            || !repo.is_absolute()
            || policy.root.starts_with(&repo)
            || repo.starts_with(&policy.root)
        {
            return Err(io::Error::other(
                "expected separate authorized repository and checkout root",
            ));
        }
        for path in policy
            .transcript_directory
            .iter()
            .chain(&policy.command_directory)
            .chain(policy.inputs.values())
            .chain(policy.toolchains.values())
            .chain(policy.tools.values().map(|tool| &tool.executable))
        {
            if (!cfg!(windows) && path.canonicalize()? != *path)
                || [&repo, &policy.root]
                    .iter()
                    .any(|root| path.starts_with(root) || root.starts_with(path))
            {
                return Err(io::Error::other("logs and inputs require separate grants"));
            }
        }
        let root = directory(&policy.root)?;
        let common = directory(&repo.join(".git"))?;
        let manager = Self {
            repo,
            policy,
            root,
            common,
            leases: Mutex::new(Some(HashMap::new())),
        };
        manager.validate()?;
        Ok(manager)
    }

    fn slot(&self, id: &str) -> io::Result<Arc<RwLock<State>>> {
        self.leases
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|leases| leases.get(id).cloned())
            .ok_or_else(|| io::Error::other("unknown or released lease"))
    }

    /// Never queue a new user behind a pending mutation or release.
    pub fn access(&self, id: &str) -> io::Result<Access> {
        let guard = self
            .slot(id)?
            .try_read_owned()
            .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
        let lease = OwnedRwLockReadGuard::try_map(guard, |state| match state {
            State::Active(lease) => Some(lease),
            _ => None,
        })
        .map_err(|_| io::Error::other("inactive lease"))?;
        self.validate()?;
        lease.tree.verify_links()?;
        Ok(Access(lease))
    }

    /// Validate the source without materializing a checkout for policy-only checks.
    pub async fn verification_revision(&self, access: &Access) -> io::Result<String> {
        let lease = &access.0;
        if !Arc::ptr_eq(&self.slot(&lease.id)?, OwnedRwLockReadGuard::rwlock(lease)) {
            return Err(io::Error::other("foreign lease"));
        }
        let info = self.inspect(lease).await?;
        if !info.clean {
            return Err(io::Error::other("verification requires a clean candidate"));
        }
        Ok(info.head)
    }

    /// Check the source at admission, but run only against the pinned commit.
    /// Neither ignored files nor later edits are inputs to the new checkout.
    /// Release the returned lease after draining the check group on all paths.
    pub async fn verification(&self, access: &Access) -> io::Result<(Info, Arc<Sandbox>)> {
        let revision = self.verification_revision(access).await?;
        self.acquire(Origin::private(revision), None, false, &mut Stop(None))
            .await
    }

    fn validate(&self) -> io::Result<()> {
        verify_dir(&self.policy.root, &self.root)?;
        verify_dir(&self.repo.join(".git"), &self.common)
    }

    // Only worktree registration/removal and the publication check share this
    // short lock. Independent leases never hold it while running user code.
    async fn metadata_lock(&self) -> io::Result<CheckoutLock> {
        #[cfg(windows)]
        let lock = platform::branch_lock(&self.common, "cadre-metadata")?;
        #[cfg(not(windows))]
        let lock = directory(&self.repo.join(".git"))?;
        timeout(Duration::from_secs(30), async {
            loop {
                match lock.try_lock() {
                    Ok(()) => {
                        self.validate()?;
                        return Ok(CheckoutLock(lock));
                    }
                    Err(fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(10)).await,
                    Err(fs::TryLockError::Error(error)) => return Err(error),
                }
            }
        })
        .await?
    }

    async fn branch_lock(&self, branch: &str, stop: &mut Stop) -> io::Result<CheckoutLock> {
        self.check_branch(branch).await?;
        stop.check()?;
        // Never unlink a lock file: a waiter could still have its inode open.
        let lock =
            platform::branch_lock(&self.common, &format!("cadre-branch-{}", component(branch)))?;
        CheckoutLock::acquire(lock, "branch in use")
    }

    async fn acquire(
        &self,
        origin: Origin,
        expected_head: Option<String>,
        writable: bool,
        stop: &mut Stop,
    ) -> io::Result<(Info, Arc<Sandbox>)> {
        stop.check()?;
        let id = token()?;
        let slot = Arc::new(RwLock::new(State::Vacant));
        let mut state = slot.write().await;
        self.leases
            .lock()
            .unwrap()
            .as_mut()
            .ok_or_else(|| io::Error::other("closed workspace"))?
            .insert(id.clone(), slot.clone());
        match self
            .prepare(&id, &mut state, origin, expected_head, writable, stop)
            .await
        {
            Ok((lease, info)) => {
                let sandbox = lease.sandbox.clone();
                *state = State::Active(lease);
                Ok((info, sandbox))
            }
            Err(error) => {
                self.release(&id, &mut state).await?;
                Err(error)
            }
        }
    }

    async fn prepare(
        &self,
        id: &str,
        state: &mut State,
        origin: Origin,
        expected_head: Option<String>,
        writable: bool,
        stop: &mut Stop,
    ) -> io::Result<(Lease, Info)> {
        let (path, branch_lock) = if origin.branch.is_empty() {
            (
                self.policy.root.join(format!(".private-{}", token()?)),
                None,
            )
        } else {
            let lock = self.branch_lock(&origin.branch, stop).await?;
            self.check_branch(&origin.base).await?;
            self.check_ref(&origin.base, &origin.base_sha).await?;
            (self.policy.root.join(component(&origin.branch)), Some(lock))
        };
        let (tree, head) = if let Some(head) = expected_head {
            let dir = directory(&path)?;
            (Tree::open(&self.repo, path, dir)?, head)
        } else {
            let _guard = stop.wait(self.metadata_lock()).await??;
            stop.check()?;
            platform::create_private(&path)?;
            let dir = directory(&path)?;
            *state = State::Creating {
                path: path.clone(),
                dir: dir.try_clone()?,
                revision: origin.base_sha.clone(),
            };
            stop.check()?;
            self.add_detached(&path, &origin.base_sha).await?;
            let tree = Tree::open(&self.repo, path, dir)?;
            tree.verify(&self.repo, "", &origin.base_sha).await?;
            stop.check()?;
            File::create_new(tree.admin.join("cadre-origin"))?
                .write_all(&serde_json::to_vec(&origin)?)?;
            (tree, origin.base_sha.clone())
        };
        let sandbox = Sandbox::new(Policy {
            root: tree.path.clone(),
            writable,
            ..self.policy.clone()
        })?;
        if matches!(state, State::Creating { .. }) && branch_lock.is_some() {
            // Attach only after checkout and policy setup succeeded. Never reset
            // an existing branch, even when its worktree has been pruned.
            stop.check()?;
            tree.attach(&origin.branch).await?;
        }
        let lease = Lease {
            id: id.to_owned(),
            tree,
            branch_lock,
            origin,
            head,
            writable,
            sandbox,
        };
        let info = self.inspect(&lease).await?;
        if !writable && !info.clean {
            return Err(io::Error::other("dirty private checkout"));
        }
        // An undelivered acquisition must take the same rollback path as failure.
        stop.check()?;
        Ok((lease, info))
    }

    // An interrupted add may leave an empty directory or a detached checkout.
    // Only reclaim the directory we created. A branch already attached is
    // persistent and must instead be reconciled by an expected-head resume.
    async fn rollback(&self, path: &Path, dir: &File, revision: &str) -> io::Result<()> {
        let _guard = self.metadata_lock().await?;
        if !path.try_exists()? {
            return Ok(());
        }
        verify_dir(path, dir)?;
        if !path.join(".git").try_exists()? {
            fs::remove_dir(path)?;
        } else {
            let tree = Tree::open(&self.repo, path.to_owned(), dir.try_clone()?)?;
            if !metadata_text(&tree.admin.join("HEAD"))?.starts_with("ref: ") {
                tree.verify(&self.repo, "", revision).await?;
                tree.discard(&self.repo).await?;
            }
        }
        Ok(())
    }

    async fn dispose(&self, lease: &Lease) -> io::Result<()> {
        if lease.branch_lock.is_none() {
            let _guard = self.metadata_lock().await?;
            self.verify(&lease.tree, &lease.origin, &lease.head).await?;
            lease.tree.discard(&self.repo).await?;
        }
        Ok(())
    }

    async fn release(&self, id: &str, state: &mut State) -> io::Result<()> {
        let result = match state {
            State::Vacant => Ok(()),
            State::Creating {
                path,
                dir,
                revision,
            } => self.rollback(path, dir, revision).await,
            State::Active(lease) => self.dispose(lease).await,
        };
        // Invalidate queued writers too, even if cleanup failed.
        *state = State::Vacant;
        if let Some(leases) = self.leases.lock().unwrap().as_mut() {
            leases.remove(id);
        }
        result
    }

    pub async fn apply(&self, op: Operation, lease_id: Option<&str>) -> io::Result<Info> {
        self.apply_inner(op, lease_id, Stop(None)).await
    }

    /// Cancel lock waits and pending mutations, but always drain a release.
    pub async fn apply_cancellable(
        &self,
        op: Operation,
        lease_id: Option<&str>,
        stop: oneshot::Receiver<()>,
    ) -> io::Result<Info> {
        let signal = (!matches!(op, Operation::Release {})).then_some(stop);
        self.apply_inner(op, lease_id, Stop(signal)).await
    }

    async fn apply_inner(
        &self,
        op: Operation,
        lease_id: Option<&str>,
        mut stop: Stop,
    ) -> io::Result<Info> {
        stop.check()?;
        if let Some(id) = lease_id {
            let mut state = stop.wait(self.slot(id)?.write_owned()).await?;
            stop.check()?;
            let State::Active(lease) = &mut *state else {
                return Err(io::Error::other("inactive lease"));
            };
            return match op {
                Operation::Inspect {} => self.inspect(lease).await,
                Operation::Diff {} => self.diff(lease).await,
                Operation::Status {} => self.status(lease).await,
                Operation::Discard { expected_head } => {
                    self.discard_changes(lease, &expected_head, &mut stop).await
                }
                Operation::Stage { expected_head } => {
                    let tree = self.stage(lease, &expected_head, &mut stop).await?;
                    let mut info = self.inspect(lease).await?;
                    info.staged_tree = Some(tree);
                    Ok(info)
                }
                Operation::Commit {
                    expected_head,
                    expected_tree,
                    message,
                } => {
                    self.commit(lease, expected_head, expected_tree, message, &mut stop)
                        .await
                }
                Operation::Publish {
                    branch,
                    expected_head,
                } => self.publish(lease, branch, expected_head, &mut stop).await,
                Operation::Release {} => {
                    let result = self.inspect(lease).await;
                    self.release(id, &mut state).await?;
                    result
                }
                _ => Err(io::Error::other("unexpected lease")),
            };
        }
        self.validate()?;
        if self.leases.lock().unwrap().is_none() {
            return Err(io::Error::other("closed workspace"));
        }
        match op {
            Operation::Checkout {
                branch,
                base,
                base_sha,
                expected_head,
            } => {
                if branch.is_empty() || branch == base {
                    return Err(io::Error::other("invalid branch"));
                }
                self.acquire(
                    Origin {
                        branch,
                        base,
                        base_sha,
                    },
                    expected_head,
                    true,
                    &mut stop,
                )
                .await
                .map(|(info, _)| info)
            }
            Operation::Private { revision, writable } => {
                let base_sha = self.resolve_revision(&revision).await?;
                self.acquire(Origin::private(base_sha), None, writable, &mut stop)
                    .await
                    .map(|(info, _)| info)
            }
            Operation::Prune {
                branch,
                expected_head,
            } => self.prune(branch, expected_head, &mut stop).await,
            _ => Err(io::Error::other("missing lease")),
        }
    }

    pub async fn close(&self) -> io::Result<()> {
        let leases = self.leases.lock().unwrap().take().unwrap_or_default();
        let mut result = Ok(());
        for (id, slot) in leases {
            let mut state = slot.write().await;
            if let Err(error) = self.release(&id, &mut state).await {
                result = Err(error);
            }
        }
        result
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use super::git::run as git;
    use super::*;
    use crate::execution::Launch;
    use tempfile::TempDir;

    async fn fixture() -> io::Result<(TempDir, Workspace, String)> {
        let dir = tempfile::tempdir_in(".")?;
        let root = dir.path().canonicalize()?;
        let repo = root.join("repo");
        let policy = Policy {
            root: root.join("branches"),
            writable: true,
            ..Policy::default()
        };
        fs::create_dir(&policy.root)?;
        fs::create_dir(&repo)?;
        git(&repo, &["init", "-q", "-b", "main"]).await?;
        git(&repo, &["config", "user.name", "Fixture"]).await?;
        git(&repo, &["config", "user.email", "fixture@example.invalid"]).await?;
        fs::write(repo.join("value"), "initial")?;
        git(&repo, &["add", "value"]).await?;
        git(&repo, &["commit", "-qm", "initial"]).await?;
        let base = git(&repo, &["rev-parse", "HEAD"]).await?;
        Ok((dir, Workspace::new(repo, policy)?, base))
    }

    fn checkout(branch: &str, base: &str, expected: Option<&str>) -> Operation {
        Operation::Checkout {
            branch: branch.into(),
            base: "main".into(),
            base_sha: base.into(),
            expected_head: expected.map(str::to_owned),
        }
    }

    fn commit(head: &str) -> Operation {
        Operation::Commit {
            expected_head: head.into(),
            expected_tree: None,
            message: "edit".into(),
        }
    }

    fn private(revision: &str, writable: bool) -> Operation {
        Operation::Private {
            revision: revision.into(),
            writable,
        }
    }

    fn checkout_path(ws: &Workspace, id: &str) -> io::Result<PathBuf> {
        Ok(ws.access(id)?.0.tree.path.clone())
    }

    async fn cancel_when(
        ws: &Workspace,
        op: Operation,
        id: Option<&str>,
        ready: impl Fn() -> bool,
    ) -> io::Result<()> {
        let (cancel, stop) = oneshot::channel();
        let (result, ()) = timeout(Duration::from_secs(10), async {
            tokio::join!(
                biased;
                ws.apply_cancellable(op, id, stop),
                async {
                    while !ready() {
                        assert!(!cancel.is_closed(), "operation settled before cancellation");
                        tokio::task::yield_now().await;
                    }
                    cancel.send(()).unwrap();
                },
            )
        })
        .await?;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        Ok(())
    }

    #[tokio::test]
    async fn transcript_grant_must_be_separate_from_all_worktrees() -> io::Result<()> {
        let (_dir, ws, _) = fixture().await?;
        for logs in [ws.repo.join("logs"), ws.policy.root.join("logs")] {
            platform::create_private(&logs)?;
            let policy = Policy {
                transcript_directory: Some(logs),
                ..ws.policy.clone()
            };
            assert!(Workspace::new(ws.repo.clone(), policy).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn branch_leases_compete_only_on_their_own_checkout() -> io::Result<()> {
        let (_dir, first, base) = fixture().await?;
        let second = Workspace::new(first.repo.clone(), first.policy.clone())?;
        let branch = "cadre/issue-42";
        let (a, b) = tokio::try_join!(
            first.apply(checkout(branch, &base, None), None),
            second.apply(checkout("other", &base, None), None)
        )?;
        let fix = first.apply(checkout("fix", &base, None), None).await?;
        assert!(first.policy.root.join("fix/.git").is_file());
        assert!(!first.policy.root.join("cadre").exists());
        let path = checkout_path(&first, &a.lease_id)?;
        assert!(second.access(&a.lease_id).is_err());
        assert!(
            second
                .verification(&first.access(&a.lease_id)?)
                .await
                .is_err()
        );
        assert!(
            first
                .apply(Operation::Inspect {}, Some(&b.lease_id))
                .await
                .is_err()
        );
        assert!(
            second
                .apply(checkout(branch, &base, Some(&base)), None)
                .await
                .is_err()
        );
        let prune = |head: &str| Operation::Prune {
            branch: branch.into(),
            expected_head: head.into(),
        };
        assert!(second.apply(prune(&base), None).await.is_err());
        fs::write(path.join("value"), "edited")?;
        let edit = first.apply(commit(&base), Some(&a.lease_id)).await?;
        assert!(edit.clean);
        assert_ne!(edit.head, base);
        assert!(first.apply(commit(&base), Some(&a.lease_id)).await.is_err());
        // Model descriptors inherited by an unrelated child between fork and exec.
        let inherited = {
            let access = first.access(&a.lease_id)?;
            (
                access.0.tree.dir.try_clone()?,
                access.0.branch_lock.as_ref().unwrap().0.try_clone()?,
            )
        };
        first.close().await?;
        assert!(first.access(&fix.lease_id).is_err());
        assert!(path.is_dir());
        assert!(second.apply(prune(&base), None).await.is_err());
        let resumed = second
            .apply(checkout(branch, &base, Some(&edit.head)), None)
            .await?;
        drop(inherited);
        assert_ne!(resumed.lease_id, a.lease_id);
        assert!(second.apply(prune(&edit.head), None).await.is_err());
        second
            .apply(Operation::Release {}, Some(&resumed.lease_id))
            .await?;
        assert!(
            second
                .apply(Operation::Inspect {}, Some(&resumed.lease_id))
                .await
                .is_err()
        );
        assert!(
            second
                .apply(prune(&edit.head), None)
                .await?
                .lease_id
                .is_empty()
        );
        assert!(!path.exists());
        assert_eq!(git(&first.repo, &["rev-parse", branch]).await?, edit.head);
        assert!(second.access(&b.lease_id).is_ok());
        second.close().await
    }

    #[tokio::test]
    async fn release_revokes_new_access_and_drains_only_its_own_lease() -> io::Result<()> {
        let (_dir, ws, base) = fixture().await?;
        let (a, b) = tokio::try_join!(
            ws.apply(private(&base, true), None),
            ws.apply(private(&base, false), None)
        )?;
        let access = ws.access(&a.lease_id)?;
        let sibling = checkout_path(&ws, &b.lease_id)?;
        let (cancel, stop) = oneshot::channel();
        cancel.send(()).unwrap();
        let (released, stale, drained) = timeout(Duration::from_secs(10), async {
            tokio::join!(
                biased;
                ws.apply_cancellable(Operation::Release {}, Some(&a.lease_id), stop),
                ws.apply(Operation::Inspect {}, Some(&a.lease_id)),
                async {
                    assert!(ws.access(&a.lease_id).is_err());
                    ws.apply(Operation::Release {}, Some(&b.lease_id)).await?;
                    assert!(!sibling.exists());
                    let (snapshot, _) = ws.verification(&access).await?;
                    ws.apply(Operation::Release {}, Some(&snapshot.lease_id)).await?;
                    assert!(access.0.tree.path.exists());
                    drop(access);
                    Ok::<_, io::Error>(())
                },
            )
        })
        .await?;
        drained?;
        released?;
        assert!(stale.is_err());
        assert!(ws.access(&a.lease_id).is_err());
        assert_eq!(fs::read_dir(&ws.policy.root)?.count(), 0);
        ws.close().await
    }

    #[tokio::test]
    async fn resumed_edits_are_inspectable_and_discard_requires_the_current_head() -> io::Result<()>
    {
        let (_dir, ws, base) = fixture().await?;
        let lease = ws.apply(checkout("fix", &base, None), None).await?;
        let path = checkout_path(&ws, &lease.lease_id)?;
        fs::write(path.join("value"), "edit")?;
        fs::write(path.join("another file"), "content")?;
        let staged = ws
            .apply(
                Operation::Stage {
                    expected_head: base.clone(),
                },
                Some(&lease.lease_id),
            )
            .await?;
        let tree = staged.staged_tree.unwrap();
        fs::write(path.join("value"), "new edit")?;
        fs::write(path.join("untracked"), "keep until discard")?;
        fs::write(ws.repo.join(".git/info/exclude"), "cache/\n")?;
        fs::create_dir(path.join("cache"))?;
        fs::write(path.join("cache/data"), "cached")?;
        ws.close().await?;

        let ws = Workspace::new(ws.repo.clone(), ws.policy.clone())?;
        let resumed = ws.apply(checkout("fix", &base, Some(&base)), None).await?;
        let id = Some(resumed.lease_id.as_str());
        let changes = ws.apply(Operation::Status {}, id).await?.changes.unwrap();
        assert_eq!(changes.staged, ["another file", "value"]);
        assert_eq!(changes.unstaged, ["value"]);
        assert_eq!(changes.untracked, ["untracked"]);
        assert!(
            ws.apply(
                Operation::Discard {
                    expected_head: "stale".into()
                },
                id
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read_to_string(path.join("value"))?, "new edit");
        assert!(
            ws.apply(
                Operation::Commit {
                    expected_head: base.clone(),
                    expected_tree: Some(tree),
                    message: "edit".into(),
                },
                id
            )
            .await
            .is_err()
        );
        assert_eq!(git(&path, &["rev-parse", "HEAD"]).await?, base);
        fs::write(path.join("extra"), "untracked")?;
        let discard = || Operation::Discard {
            expected_head: base.clone(),
        };
        let reader = ws.access(&resumed.lease_id)?;
        cancel_when(&ws, discard(), id, || ws.access(&resumed.lease_id).is_err()).await?;
        drop(reader);
        assert!(path.join("extra").exists());
        assert!(ws.apply(discard(), id).await?.clean);
        assert_eq!(fs::read_to_string(path.join("value"))?, "initial");
        assert_eq!(fs::read_to_string(path.join("cache/data"))?, "cached");
        assert!(!path.join("another file").exists() && !path.join("extra").exists());
        ws.close().await
    }

    #[tokio::test]
    async fn discard_rejects_ignored_replacements_and_read_only_leases() -> io::Result<()> {
        let (_dir, ws, base) = fixture().await?;
        let discard = || Operation::Discard {
            expected_head: base.clone(),
        };
        let reader = ws.apply(private(&base, false), None).await?;
        assert!(ws.apply(discard(), Some(&reader.lease_id)).await.is_err());
        let lease = ws.apply(checkout("fix", &base, None), None).await?;
        let path = checkout_path(&ws, &lease.lease_id)?;
        git(&path, &["rm", "--cached", "value"]).await?;
        fs::write(path.join(".gitignore"), "value\n")?;
        fs::write(path.join("value"), "protected")?;
        assert!(ws.apply(discard(), Some(&lease.lease_id)).await.is_err());
        assert_eq!(fs::read_to_string(path.join("value"))?, "protected");
        ws.close().await
    }

    #[tokio::test]
    async fn cancelling_a_queued_commit_never_stages_or_retains_a_candidate() -> io::Result<()> {
        let (_dir, ws, base) = fixture().await?;
        let id = ws.apply(private(&base, true), None).await?.lease_id;
        let reader = ws.access(&id)?;
        let path = reader.0.tree.path.clone();
        fs::write(path.join("value"), "edited")?;
        cancel_when(&ws, commit(&base), Some(&id), || ws.access(&id).is_err()).await?;
        assert!(ws.access(&id).is_ok());
        drop(reader);
        let info = ws.apply(Operation::Inspect {}, Some(&id)).await?;
        assert_eq!(info.head, base);
        assert!(!info.clean);
        assert!(
            git(&path, &["diff", "--cached", "--name-only"])
                .await?
                .is_empty()
        );
        assert!(
            git(&ws.repo, &["for-each-ref", "refs/cadre/candidates"])
                .await?
                .is_empty()
        );
        ws.close().await?;
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_publication_releases_branch_while_metadata_is_busy() -> io::Result<()> {
        let (_dir, ws, base) = fixture().await?;
        git(&ws.repo, &["branch", "target"]).await?;
        let id = ws.apply(private(&base, true), None).await?.lease_id;
        fs::write(checkout_path(&ws, &id)?.join("value"), "edited")?;
        let candidate = ws.apply(commit(&base), Some(&id)).await?;
        let publish = || Operation::Publish {
            branch: "target".into(),
            expected_head: base.clone(),
        };
        let busy = ws.metadata_lock().await?;
        let marker = ws.repo.join(".git/cadre-branch-target");
        cancel_when(&ws, publish(), Some(&id), || marker.exists()).await?;
        assert!(ws.access(&id).is_ok());
        drop(busy);
        assert_eq!(git(&ws.repo, &["rev-parse", "target"]).await?, base);
        assert_eq!(ws.apply(publish(), Some(&id)).await?.head, candidate.head);
        ws.close().await
    }

    #[tokio::test]
    async fn cancellation_after_prune_locks_preserves_the_checkout() -> io::Result<()> {
        let (_dir, ws, base) = fixture().await?;
        let lease = ws.apply(checkout("edit", &base, None), None).await?;
        ws.apply(Operation::Release {}, Some(&lease.lease_id))
            .await?;
        let prune = Operation::Prune {
            branch: "edit".into(),
            expected_head: base.clone(),
        };
        let path = ws.policy.root.join("edit");
        // The checkout lock is held only after both branch and metadata admission.
        cancel_when(&ws, prune, None, || {
            checkout_lock(&ws.repo, &path, &directory(&path).unwrap()).is_err()
        })
        .await?;
        ws.apply(checkout("edit", &base, Some(&base)), None).await?;
        ws.close().await
    }

    #[tokio::test]
    async fn cancelled_checkout_drains_add_and_removes_the_undelivered_tree() -> io::Result<()> {
        let (_dir, ws, base) = fixture().await?;
        cancel_when(&ws, private(&base, true), None, || {
            fs::read_dir(&ws.policy.root).unwrap().next().is_some()
        })
        .await?;
        assert!(ws.leases.lock().unwrap().as_ref().unwrap().is_empty());
        assert_eq!(fs::read_dir(&ws.policy.root)?.count(), 0);
        let trees = git(&ws.repo, &["worktree", "list", "--porcelain"]).await?;
        assert_eq!(trees.matches("worktree ").count(), 1);
        ws.close().await
    }

    #[tokio::test]
    async fn verification_checks_out_only_the_reserved_commit() -> io::Result<()> {
        let (_dir, ws, base) = fixture().await?;
        let id = ws.apply(private(&base, true), None).await?.lease_id;
        let source = checkout_path(&ws, &id)?;
        fs::write(source.join(".gitignore"), "artifact\n")?;
        fs::write(source.join("artifact"), "stale")?;
        fs::write(source.join("value"), "verified")?;
        assert!(ws.verification(&ws.access(&id)?).await.is_err());
        assert!(ws.verification_revision(&ws.access(&id)?).await.is_err());
        let candidate = ws.apply(commit(&base), Some(&id)).await?;
        let access = ws.access(&id)?;
        let busy = ws.metadata_lock().await?;
        let revision = timeout(Duration::from_secs(5), ws.verification_revision(&access)).await??;
        assert_eq!(revision, candidate.head);
        assert_eq!(fs::read_dir(&ws.policy.root)?.count(), 1);
        drop(busy);
        let (snapshot, sandbox) = ws.verification(&access).await?;
        assert_eq!(snapshot.head, candidate.head);
        assert_ne!(snapshot.head, base);
        assert!(snapshot.clean);
        let mut write = Launch::new("/usr/bin/true", [""]);
        write.writable = Some(true);
        assert!(sandbox.resolve(&write).is_err());
        let path = checkout_path(&ws, &snapshot.lease_id)?;
        fs::write(source.join("value"), "changed while running")?;
        assert_eq!(fs::read_to_string(path.join("value"))?, "verified");
        assert!(!path.join("artifact").exists());
        ws.apply(Operation::Release {}, Some(&snapshot.lease_id))
            .await?;
        assert!(!path.exists());
        assert!(source.exists());
        drop(access);
        ws.close().await
    }

    #[tokio::test]
    async fn isolated_private_candidates_publish_by_compare_and_swap() -> io::Result<()> {
        let (_dir, ws, base) = fixture().await?;
        let target = "cadre/target";
        git(&ws.repo, &["branch", target]).await?;
        let a = ws.apply(private("main", true), None).await?.lease_id;
        let b = ws.apply(private(&base, true), None).await?.lease_id;
        let scan = ws.apply(private(&base, false), None).await?.lease_id;
        let mut launch = Launch::new("/usr/bin/true", [""]);
        launch.writable = Some(true);
        assert!(ws.access(&scan)?.sandbox().resolve(&launch).is_err());
        assert!(ws.apply(commit(&base), Some(&scan)).await.is_err());
        let left = checkout_path(&ws, &a)?;
        let right = checkout_path(&ws, &b)?;
        fs::write(left.join("value"), "left")?;
        assert_eq!(fs::read_to_string(right.join("value"))?, "initial");
        fs::write(right.join("value"), "right")?;
        let publish = |branch: &str| Operation::Publish {
            branch: branch.into(),
            expected_head: base.clone(),
        };
        assert!(ws.apply(publish(target), Some(&a)).await.is_err());
        let candidate = ws.apply(commit(&base), Some(&a)).await?;
        assert!(ws.apply(publish("main"), Some(&a)).await.is_err());
        assert_eq!(
            ws.apply(publish(target), Some(&a)).await?.head,
            candidate.head
        );
        let other = ws.apply(commit(&base), Some(&b)).await?;
        assert!(ws.apply(publish(target), Some(&b)).await.is_err());
        assert_eq!(git(&ws.repo, &["rev-parse", target]).await?, candidate.head);
        assert_eq!(git(&ws.repo, &["rev-parse", "HEAD"]).await?, base);
        assert_eq!(fs::read_to_string(ws.repo.join("value"))?, "initial");
        ws.apply(Operation::Release {}, Some(&b)).await?;
        assert!(!right.exists());
        assert_eq!(fs::read_to_string(left.join("value"))?, "left");
        let retained = format!("refs/cadre/candidates/{}", other.head);
        assert_eq!(git(&ws.repo, &["rev-parse", &retained]).await?, other.head);
        fs::write(left.join("scratch"), "discard")?;
        ws.close().await?;
        assert_eq!(fs::read_dir(&ws.policy.root)?.count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn rollback_and_removal_only_touch_owned_verified_worktrees() -> io::Result<()> {
        let (_dir, ws, base) = fixture().await?;
        git(&ws.repo, &["branch", "taken"]).await?;
        assert!(
            ws.apply(checkout("taken", &base, None), None)
                .await
                .is_err()
        );
        assert!(!ws.policy.root.join("taken").exists());
        assert_eq!(git(&ws.repo, &["rev-parse", "taken"]).await?, base);
        assert!(
            ws.apply(checkout("../escape", &base, None), None)
                .await
                .is_err()
        );
        let path = ws.policy.root.join("incomplete");
        fs::create_dir(&path)?;
        fs::write(path.join(".git"), "incomplete")?;
        assert!(
            ws.apply(checkout("incomplete", &base, Some(&base)), None)
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(path.join(".git"))?, "incomplete");
        let a = ws.apply(private(&base, true), None).await?.lease_id;
        let b = ws.apply(private(&base, true), None).await?.lease_id;
        let changed = checkout_path(&ws, &a)?;
        let intact = checkout_path(&ws, &b)?;
        fs::write(
            ws.access(&a)?.0.tree.admin.join("gitdir"),
            text(&ws.repo.join(".git"))?,
        )?;
        assert!(ws.apply(Operation::Release {}, Some(&a)).await.is_err());
        assert!(ws.access(&a).is_err());
        ws.close().await?;
        assert!(changed.exists());
        assert!(!intact.exists());
        assert_eq!(git(&ws.repo, &["rev-parse", "HEAD"]).await?, base);
        Ok(())
    }
}
