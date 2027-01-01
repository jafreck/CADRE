//! One persistent checkout per session. Git owns branch and worktree metadata.
use crate::execution::{Policy, Sandbox, capture};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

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
    Commit {
        expected_head: String,
        message: String,
    },
    Inspect {},
    Release {},
    Prune {
        branch: String,
        expected_head: String,
    },
}

#[derive(Serialize, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub branch: String,
    pub head: String,
    pub base_sha: String,
    pub clean: bool,
}

struct Lease {
    lock: File,
    path: PathBuf,
    branch: String,
    base: String,
    base_sha: String,
    sandbox: Arc<Sandbox>,
}

pub struct Workspace {
    repo: PathBuf,
    policy: Policy,
    root: File,
    common: File,
    lease: Option<Lease>,
}

async fn git(cwd: &Path, args: &[&str]) -> io::Result<String> {
    let mut child = Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(cwd)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "commit.gpgSign=false",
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
    let (exit, (bytes, truncated)) = timeout(Duration::from_secs(10), async {
        tokio::try_join!(child.wait(), capture(stdout))
    })
    .await??;
    if !exit.success() || truncated {
        return Err(io::Error::other("Git operation failed or output too large"));
    }
    String::from_utf8(bytes)
        .map(|s| s.trim_end_matches('\n').to_owned())
        .map_err(io::Error::other)
}

fn valid_branch(name: &str) -> bool {
    (1..=80).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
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
        let root = File::open(&policy.root)?;
        let common = File::open(repo.join(".git"))?;
        let manager = Self {
            repo,
            policy,
            root,
            common,
            lease: None,
        };
        manager.validate()?;
        Ok(manager)
    }

    pub fn sandbox(&self) -> Option<Arc<Sandbox>> {
        self.lease.as_ref().map(|l| l.sandbox.clone())
    }

    fn validate(&self) -> io::Result<()> {
        verify_dir(&self.policy.root, &self.root)?;
        verify_dir(&self.repo.join(".git"), &self.common)
    }

    fn lock(&self) -> io::Result<File> {
        // Kernel advisory locking on the existing common Git directory is
        // intentionally repository-wide. Closing the last descriptor releases it.
        let lock = File::open(self.repo.join(".git"))?;
        lock.try_lock()
            .map_err(|_| io::Error::other("repository already leased"))?;
        Ok(lock)
    }

    async fn validate_checkout(&self, path: &Path, branch: &str) -> io::Result<String> {
        if path.canonicalize()? != path
            || !path.join(".git").symlink_metadata()?.is_file()
            || git(path, &["rev-parse", "--show-toplevel"]).await? != path.to_string_lossy()
            || git(
                path,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .await?
                != self.repo.join(".git").to_string_lossy()
            || git(path, &["symbolic-ref", "HEAD"]).await? != format!("refs/heads/{branch}")
        {
            return Err(io::Error::other("worktree identity mismatch"));
        }
        git(path, &["rev-parse", "HEAD"]).await
    }

    async fn base_head(&self, base: &str) -> io::Result<String> {
        git(
            &self.repo,
            &["rev-parse", "--verify", &format!("refs/heads/{base}")],
        )
        .await
    }

    async fn inspect(&self) -> io::Result<Info> {
        let lease = self
            .lease
            .as_ref()
            .ok_or_else(|| io::Error::other("missing lease"))?;
        let head = self.validate_checkout(&lease.path, &lease.branch).await?;
        if self.base_head(&lease.base).await? != lease.base_sha {
            return Err(io::Error::other("base moved"));
        }
        git(
            &lease.path,
            &["merge-base", "--is-ancestor", &lease.base_sha, &head],
        )
        .await?;
        let clean = git(
            &lease.path,
            &["status", "--porcelain", "--untracked-files=normal"],
        )
        .await?
        .is_empty();
        Ok(Info {
            branch: lease.branch.clone(),
            head,
            base_sha: lease.base_sha.clone(),
            clean,
        })
    }

    pub async fn apply(&mut self, op: Operation) -> io::Result<Info> {
        self.validate()?;
        match op {
            Operation::Checkout {
                branch,
                base,
                base_sha,
                expected_head,
            } => {
                if self.lease.is_some()
                    || !valid_branch(&branch)
                    || !valid_branch(&base)
                    || branch == base
                {
                    return Err(io::Error::other("invalid branch or lease already active"));
                }
                let lock = self.lock()?;
                if self.base_head(&base).await? != base_sha {
                    return Err(io::Error::other("stale base"));
                }
                let path = self.policy.root.join(&branch);
                if expected_head.is_none() {
                    if path.try_exists()? {
                        return Err(io::Error::other(
                            "existing checkout requires reconciliation",
                        ));
                    }
                    git(
                        &self.repo,
                        &[
                            "worktree",
                            "add",
                            "-b",
                            &branch,
                            path.to_str()
                                .ok_or_else(|| io::Error::other("invalid path"))?,
                            &base_sha,
                        ],
                    )
                    .await?;
                }
                let head = self.validate_checkout(&path, &branch).await?;
                if head != expected_head.unwrap_or_else(|| base_sha.clone()) {
                    return Err(io::Error::other("stale checkout head"));
                }
                let sandbox = Sandbox::new(Policy {
                    root: path.clone(),
                    ..self.policy.clone()
                })?;
                self.lease = Some(Lease {
                    lock,
                    path,
                    branch,
                    base,
                    base_sha,
                    sandbox,
                });
                let result = self.inspect().await;
                if result.is_err() {
                    self.lease = None;
                }
                result
            }
            Operation::Inspect {} => self.inspect().await,
            Operation::Commit {
                expected_head,
                message,
            } => {
                let info = self.inspect().await?;
                if info.head != expected_head || message.trim().is_empty() || message.len() > 512 {
                    return Err(io::Error::other("invalid commit request or stale head"));
                }
                let path = &self.lease.as_ref().unwrap().path;
                git(path, &["add", "-A", "--", "."]).await?;
                git(path, &["commit", "-m", &message]).await?;
                self.inspect().await
            }
            Operation::Release {} => {
                let result = self.inspect().await;
                if let Some(lease) = self.lease.take() {
                    lease.lock.unlock()?;
                }
                result
            }
            Operation::Prune {
                branch,
                expected_head,
            } => {
                if self.lease.is_some() || !valid_branch(&branch) {
                    return Err(io::Error::other("invalid prune target"));
                }
                let _lock = self.lock()?;
                let path = self.policy.root.join(&branch);
                let head = self.validate_checkout(&path, &branch).await?;
                if head != expected_head {
                    return Err(io::Error::other("stale prune target"));
                }
                git(
                    &self.repo,
                    &[
                        "worktree",
                        "remove",
                        "--",
                        path.to_str()
                            .ok_or_else(|| io::Error::other("invalid path"))?,
                    ],
                )
                .await?;
                Ok(Info {
                    branch,
                    head,
                    base_sha: String::new(),
                    clean: true,
                })
            }
        }
    }
}
