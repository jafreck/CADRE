//! Independently leased Git worktrees. The runtime drains each sandbox before
//! mutating or releasing its lease; branch locks also cover other processes.
use crate::execution::{Policy, Sandbox, capture};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustix::fs::{Mode, OFlags, openat};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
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
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Origin {
    branch: String,
    base: String,
    base_sha: String,
}

struct Tree {
    path: PathBuf,
    dir: File,
    admin: PathBuf,
    metadata: File,
}

struct Lease {
    tree: Tree,
    // Absent for a detached, disposable checkout.
    branch_lock: Option<File>,
    origin: Origin,
    head: String,
    writable: bool,
    sandbox: Arc<Sandbox>,
}

struct Creation {
    path: PathBuf,
    dir: File,
    revision: String,
}

pub struct Workspace {
    repo: PathBuf,
    policy: Policy,
    root: File,
    common: File,
    leases: HashMap<String, Lease>,
    creating: Option<Creation>,
}

async fn git(cwd: &Path, args: &[&str]) -> io::Result<String> {
    let mut child = Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .current_dir(cwd)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.allow=never",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().unwrap();
    let result = timeout(Duration::from_secs(10), async {
        tokio::try_join!(child.wait(), capture(stdout))
    })
    .await;
    if result.is_err() {
        let _ = child.kill().await;
    }
    let (exit, (bytes, truncated)) = result??;
    if !exit.success() || truncated {
        return Err(io::Error::other("Git operation failed or output too large"));
    }
    String::from_utf8(bytes)
        .map(|s| s.trim_end_matches('\n').to_owned())
        .map_err(io::Error::other)
}

fn token() -> io::Result<String> {
    let mut bytes = [0; 24];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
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

fn metadata_text(path: &Path) -> io::Result<String> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() > 8192 {
        return Err(io::Error::other("invalid worktree metadata"));
    }
    fs::read_to_string(path)
}

fn verify_dir(path: &Path, fd: &File) -> io::Result<()> {
    let pinned = fd.metadata()?;
    let now = path.metadata()?;
    if path.canonicalize()? != path
        || !now.is_dir()
        || now.ino() != pinned.ino()
        || now.dev() != pinned.dev()
    {
        return Err(io::Error::other("workspace directory changed"));
    }
    Ok(())
}

impl Tree {
    fn open(repo: &Path, path: PathBuf, dir: File) -> io::Result<Self> {
        verify_dir(&path, &dir)?;
        dir.try_lock()
            .map_err(|_| io::Error::other("checkout in use"))?;
        let link = metadata_text(&path.join(".git"))?;
        let admin = PathBuf::from(
            link.strip_prefix("gitdir: ")
                .ok_or_else(|| io::Error::other("not a linked worktree"))?
                .trim_end_matches('\n'),
        );
        if admin.parent() != Some(&repo.join(".git/worktrees")) {
            return Err(io::Error::other("foreign worktree"));
        }
        let metadata = File::open(&admin)?;
        let tree = Self {
            path,
            dir,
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
        if metadata_text(&link)? != format!("gitdir: {}\n", text(&self.admin)?)
            || metadata_text(&self.admin.join("gitdir"))? != format!("{}\n", text(&link)?)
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

    async fn verify(&self, repo: &Path, branch: &str, head: &str) -> io::Result<()> {
        self.verify_links()?;
        let reference = if branch.is_empty() {
            "HEAD".to_owned()
        } else {
            format!("refs/heads/{branch}")
        };
        let raw = if branch.is_empty() {
            head.to_owned()
        } else {
            format!("ref: {reference}")
        };
        if metadata_text(&self.admin.join("HEAD"))? != format!("{raw}\n")
            || git(
                &self.path,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--show-toplevel",
                    "--git-common-dir",
                    "--absolute-git-dir",
                    "--symbolic-full-name",
                    "HEAD",
                ],
            )
            .await?
                != format!(
                    "{}\n{}/.git\n{}\n{reference}",
                    text(&self.path)?,
                    text(repo)?,
                    text(&self.admin)?
                )
            || git(&self.path, &["rev-parse", "--verify", "HEAD^{commit}"]).await? != head
        {
            return Err(io::Error::other("worktree identity or head changed"));
        }
        Ok(())
    }

    async fn clean(&self) -> io::Result<bool> {
        Ok(git(
            &self.path,
            &["status", "--porcelain", "--untracked-files=normal"],
        )
        .await?
        .is_empty())
    }
}

impl Workspace {
    pub fn new(repo: PathBuf, policy: Policy) -> io::Result<Self> {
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
        {
            if path.canonicalize()? != *path
                || [&repo, &policy.root]
                    .iter()
                    .any(|root| path.starts_with(root) || root.starts_with(path))
            {
                return Err(io::Error::other("logs and inputs require separate grants"));
            }
        }
        let root = File::open(&policy.root)?;
        let common = File::open(repo.join(".git"))?;
        let manager = Self {
            repo,
            policy,
            root,
            common,
            leases: HashMap::new(),
            creating: None,
        };
        manager.validate()?;
        Ok(manager)
    }

    pub fn sandbox(&self, id: &str) -> Option<Arc<Sandbox>> {
        let lease = self.leases.get(id)?;
        self.validate().ok()?;
        lease.tree.verify_links().ok()?;
        Some(lease.sandbox.clone())
    }

    fn validate(&self) -> io::Result<()> {
        verify_dir(&self.policy.root, &self.root)?;
        verify_dir(&self.repo.join(".git"), &self.common)
    }

    // Only worktree registration/removal and the publication check share this
    // short lock. Independent leases never hold it while running user code.
    async fn metadata_lock(&self) -> io::Result<File> {
        let lock = File::open(self.repo.join(".git"))?;
        timeout(Duration::from_secs(30), async {
            loop {
                match lock.try_lock() {
                    Ok(()) => {
                        self.validate()?;
                        return Ok(lock);
                    }
                    Err(fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(10)).await,
                    Err(fs::TryLockError::Error(error)) => return Err(error),
                }
            }
        })
        .await?
    }

    async fn check_branch(&self, name: &str) -> io::Result<()> {
        if !(1..=128).contains(&name.len())
            || name.starts_with('-')
            || git(&self.repo, &["check-ref-format", "--branch", name]).await? != name
        {
            return Err(io::Error::other("invalid branch"));
        }
        Ok(())
    }

    async fn branch_lock(&self, branch: &str) -> io::Result<File> {
        self.check_branch(branch).await?;
        // Never unlink a lock file: a waiter could still have its inode open.
        let lock = File::from(openat(
            &self.common,
            format!("cadre-branch-{}", component(branch)),
            OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        lock.try_lock()
            .map_err(|_| io::Error::other("branch in use"))?;
        Ok(lock)
    }

    async fn check_ref(&self, branch: &str, expected: &str) -> io::Result<()> {
        let reference = format!("refs/heads/{branch}");
        if git(&self.repo, &["show-ref", "--verify", "--hash", &reference]).await? != expected
            || git(
                &self.repo,
                &["rev-parse", "--verify", "--symbolic-full-name", &reference],
            )
            .await?
                != reference
        {
            return Err(io::Error::other("missing or stale branch"));
        }
        Ok(())
    }

    async fn verify(&self, tree: &Tree, origin: &Origin, head: &str) -> io::Result<()> {
        self.validate()?;
        tree.verify(&self.repo, &origin.branch, head).await?;
        if tree.origin()? != *origin {
            return Err(io::Error::other("checkout origin changed"));
        }
        if !origin.branch.is_empty() {
            self.check_ref(&origin.base, &origin.base_sha).await?;
        }
        git(
            &tree.path,
            &["merge-base", "--is-ancestor", &origin.base_sha, head],
        )
        .await?;
        Ok(())
    }

    async fn inspect(&self, id: &str, lease: &Lease) -> io::Result<Info> {
        self.verify(&lease.tree, &lease.origin, &lease.head).await?;
        Ok(Info {
            lease_id: id.to_owned(),
            branch: lease.origin.branch.clone(),
            head: lease.head.clone(),
            base_sha: lease.origin.base_sha.clone(),
            clean: lease.tree.clean().await?,
            changed_paths: None,
        })
    }

    async fn acquire(
        &mut self,
        origin: Origin,
        expected_head: Option<String>,
        writable: bool,
    ) -> io::Result<Info> {
        let id = token()?;
        let (path, branch_lock) = if origin.branch.is_empty() {
            (
                self.policy.root.join(format!(".private-{}", token()?)),
                None,
            )
        } else {
            let lock = self.branch_lock(&origin.branch).await?;
            self.check_branch(&origin.base).await?;
            self.check_ref(&origin.base, &origin.base_sha).await?;
            (self.policy.root.join(component(&origin.branch)), Some(lock))
        };
        let (tree, head) = if let Some(head) = expected_head {
            let dir = File::open(&path)?;
            (Tree::open(&self.repo, path, dir)?, head)
        } else {
            let _guard = self.metadata_lock().await?;
            fs::DirBuilder::new().mode(0o700).create(&path)?;
            let dir = File::open(&path)?;
            self.creating = Some(Creation {
                path: path.clone(),
                dir: dir.try_clone()?,
                revision: origin.base_sha.clone(),
            });
            git(
                &self.repo,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    "--",
                    text(&path)?,
                    &origin.base_sha,
                ],
            )
            .await?;
            let tree = Tree::open(&self.repo, path, dir)?;
            tree.verify(&self.repo, "", &origin.base_sha).await?;
            File::create_new(tree.admin.join("cadre-origin"))?
                .write_all(&serde_json::to_vec(&origin)?)?;
            (tree, origin.base_sha.clone())
        };
        let sandbox = Sandbox::new(Policy {
            root: tree.path.clone(),
            writable,
            ..self.policy.clone()
        })?;
        if self.creating.is_some() && branch_lock.is_some() {
            // Attach only after checkout and policy setup succeeded. Never reset
            // an existing branch, even when its worktree has been pruned.
            git(&tree.path, &["switch", "--no-track", "-c", &origin.branch]).await?;
            self.creating = None;
        }
        let lease = Lease {
            tree,
            branch_lock,
            origin,
            head,
            writable,
            sandbox,
        };
        let info = self.inspect(&id, &lease).await?;
        self.creating = None;
        self.leases.insert(id, lease);
        Ok(info)
    }

    // An interrupted add may leave an empty directory or a detached checkout.
    // Only reclaim the directory we created. A branch already attached is
    // persistent and must instead be reconciled by an expected-head resume.
    async fn rollback(&mut self) -> io::Result<()> {
        let Some(creation) = &self.creating else {
            return Ok(());
        };
        let _guard = self.metadata_lock().await?;
        if !creation.path.try_exists()? {
            self.creating = None;
            return Ok(());
        }
        verify_dir(&creation.path, &creation.dir)?;
        if !creation.path.join(".git").try_exists()? {
            fs::remove_dir(&creation.path)?;
        } else {
            let tree = Tree::open(&self.repo, creation.path.clone(), creation.dir.try_clone()?)?;
            if !metadata_text(&tree.admin.join("HEAD"))?.starts_with("ref: ") {
                tree.verify(&self.repo, "", &creation.revision).await?;
                git(
                    &self.repo,
                    &["worktree", "remove", "--force", "--", text(&tree.path)?],
                )
                .await?;
            }
        }
        self.creating = None;
        Ok(())
    }

    async fn commit(&mut self, id: &str, expected: String, message: String) -> io::Result<Info> {
        let lease = &self.leases[id];
        if !lease.writable
            || lease.head != expected
            || message.trim().is_empty()
            || message.len() > 512
        {
            return Err(io::Error::other("invalid commit request or stale head"));
        }
        self.verify(&lease.tree, &lease.origin, &expected).await?;
        let path = &lease.tree.path;
        git(path, &["add", "-A", "--", "."]).await?;
        let tree = git(path, &["write-tree"]).await?;
        if git(path, &["rev-parse", "HEAD^{tree}"]).await? == tree {
            return Err(io::Error::other("nothing to commit"));
        }
        let head = git(
            path,
            &["commit-tree", &tree, "-p", &expected, "-m", &message],
        )
        .await?;
        self.verify(&lease.tree, &lease.origin, &expected).await?;
        let reference = if lease.branch_lock.is_some() {
            format!("refs/heads/{}", lease.origin.branch)
        } else {
            // A detached commit must survive release and reflog expiry. The
            // application can later remove this content-addressed retention ref.
            git(
                path,
                &[
                    "update-ref",
                    "--no-deref",
                    &format!("refs/cadre/candidates/{head}"),
                    &head,
                ],
            )
            .await?;
            "HEAD".to_owned()
        };
        git(
            path,
            &["update-ref", "--no-deref", &reference, &head, &expected],
        )
        .await?;
        self.leases.get_mut(id).unwrap().head = head;
        self.inspect(id, &self.leases[id]).await
    }

    async fn publish(&self, id: &str, branch: String, expected: String) -> io::Result<Info> {
        let lease = &self.leases[id];
        if lease.branch_lock.is_some() || !lease.writable {
            return Err(io::Error::other("expected a writable private lease"));
        }
        let _branch = self.branch_lock(&branch).await?;
        let _guard = self.metadata_lock().await?;
        self.check_ref(&branch, &expected).await?;
        let reference = format!("refs/heads/{branch}");
        let checkouts = git(&self.repo, &["worktree", "list", "--porcelain", "-z"]).await?;
        if checkouts
            .split('\0')
            .any(|line| line.strip_prefix("branch ") == Some(&reference))
        {
            return Err(io::Error::other("target branch checked out"));
        }
        let mut info = self.inspect(id, lease).await?;
        if !info.clean {
            return Err(io::Error::other("dirty candidate"));
        }
        git(
            &self.repo,
            &["merge-base", "--is-ancestor", &expected, &info.head],
        )
        .await?;
        git(
            &self.repo,
            &[
                "update-ref",
                "--no-deref",
                &reference,
                &info.head,
                &expected,
            ],
        )
        .await?;
        info.branch = branch;
        Ok(info)
    }

    async fn prune(&self, branch: String, head: String) -> io::Result<Info> {
        let _branch = self.branch_lock(&branch).await?;
        let _guard = self.metadata_lock().await?;
        let path = self.policy.root.join(component(&branch));
        let dir = File::open(&path)?;
        let tree = Tree::open(&self.repo, path, dir)?;
        let origin = tree.origin()?;
        if origin.branch != branch {
            return Err(io::Error::other("wrong prune target"));
        }
        self.verify(&tree, &origin, &head).await?;
        if !tree.clean().await? {
            return Err(io::Error::other("dirty prune target"));
        }
        git(&self.repo, &["worktree", "remove", "--", text(&tree.path)?]).await?;
        Ok(Info {
            lease_id: String::new(),
            branch,
            head,
            base_sha: String::new(),
            clean: true,
            changed_paths: None,
        })
    }

    async fn dispose(&self, lease: &Lease) -> io::Result<()> {
        if lease.branch_lock.is_none() {
            let _guard = self.metadata_lock().await?;
            self.verify(&lease.tree, &lease.origin, &lease.head).await?;
            git(
                &self.repo,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    "--",
                    text(&lease.tree.path)?,
                ],
            )
            .await?;
        }
        Ok(())
    }

    pub async fn apply(&mut self, op: Operation, lease_id: Option<&str>) -> io::Result<Info> {
        self.validate()?;
        self.rollback().await?;
        if let Some(id) = lease_id {
            let lease = self
                .leases
                .get(id)
                .ok_or_else(|| io::Error::other("unknown lease"))?;
            return match op {
                Operation::Inspect {} => self.inspect(id, lease).await,
                Operation::Diff {} => {
                    let mut info = self.inspect(id, lease).await?;
                    let paths = git(
                        &self.repo,
                        &[
                            "diff",
                            "--no-ext-diff",
                            "--no-renames",
                            "--name-only",
                            "-z",
                            &info.base_sha,
                            &info.head,
                            "--",
                        ],
                    )
                    .await?;
                    info.changed_paths =
                        Some(paths.split_terminator('\0').map(str::to_owned).collect());
                    Ok(info)
                }
                Operation::Commit {
                    expected_head,
                    message,
                } => self.commit(id, expected_head, message).await,
                Operation::Publish {
                    branch,
                    expected_head,
                } => self.publish(id, branch, expected_head).await,
                Operation::Release {} => {
                    let result = self.inspect(id, lease).await;
                    let cleanup = self.dispose(lease).await;
                    self.leases.remove(id);
                    cleanup?;
                    result
                }
                _ => Err(io::Error::other("unexpected lease")),
            };
        }
        let result = match op {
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
                )
                .await
            }
            Operation::Private { revision, writable } => {
                if revision.is_empty() || revision.len() > 1024 {
                    return Err(io::Error::other("invalid revision"));
                }
                let base_sha = git(
                    &self.repo,
                    &[
                        "rev-parse",
                        "--verify",
                        "--end-of-options",
                        &format!("{revision}^{{commit}}"),
                    ],
                )
                .await?;
                self.acquire(
                    Origin {
                        branch: String::new(),
                        base: String::new(),
                        base_sha,
                    },
                    None,
                    writable,
                )
                .await
            }
            Operation::Prune {
                branch,
                expected_head,
            } => self.prune(branch, expected_head).await,
            _ => Err(io::Error::other("missing lease")),
        };
        self.rollback().await?;
        result
    }

    pub async fn close(&mut self) -> io::Result<()> {
        let mut result = self.rollback().await;
        for lease in self.leases.values() {
            if let Err(error) = self.dispose(lease).await {
                result = Err(error);
            }
        }
        self.leases.clear();
        result
    }
}

#[cfg(test)]
mod tests {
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
            message: "edit".into(),
        }
    }

    fn private(revision: &str, writable: bool) -> Operation {
        Operation::Private {
            revision: revision.into(),
            writable,
        }
    }

    #[tokio::test]
    async fn transcript_grant_must_be_separate_from_all_worktrees() -> io::Result<()> {
        let (_dir, ws, _) = fixture().await?;
        for logs in [ws.repo.join("logs"), ws.policy.root.join("logs")] {
            fs::DirBuilder::new().mode(0o700).create(&logs)?;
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
        let (_dir, mut first, base) = fixture().await?;
        let mut second = Workspace::new(first.repo.clone(), first.policy.clone())?;
        let branch = "cadre/issue-42";
        let (a, b) = tokio::try_join!(
            first.apply(checkout(branch, &base, None), None),
            second.apply(checkout("other", &base, None), None)
        )?;
        let fix = first.apply(checkout("fix", &base, None), None).await?;
        assert!(first.policy.root.join("fix/.git").is_file());
        assert!(!first.policy.root.join("cadre").exists());
        let path = first.leases[&a.lease_id].tree.path.clone();
        assert!(second.sandbox(&a.lease_id).is_none());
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
        first.close().await?;
        assert!(first.sandbox(&fix.lease_id).is_none());
        assert!(path.is_dir());
        assert!(second.apply(prune(&base), None).await.is_err());
        let resumed = second
            .apply(checkout(branch, &base, Some(&edit.head)), None)
            .await?;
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
        assert!(second.sandbox(&b.lease_id).is_some());
        second.close().await
    }

    #[tokio::test]
    async fn isolated_private_candidates_publish_by_compare_and_swap() -> io::Result<()> {
        let (_dir, mut ws, base) = fixture().await?;
        let target = "cadre/target";
        git(&ws.repo, &["branch", target]).await?;
        let a = ws.apply(private("main", true), None).await?.lease_id;
        let b = ws.apply(private(&base, true), None).await?.lease_id;
        let scan = ws.apply(private(&base, false), None).await?.lease_id;
        let mut launch = Launch::new("/usr/bin/true", [""]);
        launch.writable = Some(true);
        assert!(ws.sandbox(&scan).unwrap().resolve(&launch).is_err());
        assert!(ws.apply(commit(&base), Some(&scan)).await.is_err());
        let left = ws.leases[&a].tree.path.clone();
        let right = ws.leases[&b].tree.path.clone();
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
        let (_dir, mut ws, base) = fixture().await?;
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
        let changed = ws.leases[&a].tree.path.clone();
        let intact = ws.leases[&b].tree.path.clone();
        fs::write(
            ws.leases[&a].tree.admin.join("gitdir"),
            text(&ws.repo.join(".git"))?,
        )?;
        assert!(ws.apply(Operation::Release {}, Some(&a)).await.is_err());
        assert!(ws.sandbox(&a).is_none());
        ws.close().await?;
        assert!(changed.exists());
        assert!(!intact.exists());
        assert_eq!(git(&ws.repo, &["rev-parse", "HEAD"]).await?, base);
        Ok(())
    }
}
