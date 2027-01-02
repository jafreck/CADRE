//! Git commands and their identity, ancestry and compare-and-swap checks.
//! Lease registration and cleanup belong to the workspace, not the Git driver.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use super::platform::run;
use super::{
    Changes, Info, Lease, Origin, Stop, Tree, Workspace, component, directory, git_path,
    metadata_text,
};
use std::io;
use std::path::Path;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) async fn run(cwd: &Path, args: &[&str]) -> io::Result<String> {
    use std::process::Stdio;
    let mut child = super::platform::git_command()?
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .current_dir(cwd)
        .args(["-c", "core.fsmonitor=false", "-c", "protocol.allow=never"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::try_join!(child.wait(), crate::execution::capture(stdout))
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

impl Tree {
    pub(super) async fn verify(&self, repo: &Path, branch: &str, head: &str) -> io::Result<()> {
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
            || run(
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
                    git_path(&self.path)?,
                    git_path(repo)?,
                    git_path(&self.admin)?
                )
            || run(&self.path, &["rev-parse", "--verify", "HEAD^{commit}"]).await? != head
        {
            return Err(io::Error::other("worktree identity or head changed"));
        }
        Ok(())
    }

    async fn clean(&self) -> io::Result<bool> {
        Ok(run(
            &self.path,
            &["status", "--porcelain", "--untracked-files=normal"],
        )
        .await?
        .is_empty())
    }

    pub(super) async fn attach(&self, branch: &str) -> io::Result<()> {
        run(&self.path, &["switch", "--no-track", "-c", branch]).await?;
        Ok(())
    }

    pub(super) async fn discard(&self, repo: &Path) -> io::Result<()> {
        run(
            repo,
            &[
                "worktree",
                "remove",
                "--force",
                "--",
                &git_path(&self.path)?,
            ],
        )
        .await?;
        Ok(())
    }
}

impl Workspace {
    pub(super) async fn add_detached(&self, path: &Path, sha: &str) -> io::Result<()> {
        run(
            &self.repo,
            &["worktree", "add", "--detach", "--", &git_path(path)?, sha],
        )
        .await?;
        Ok(())
    }

    pub(super) async fn resolve_revision(&self, revision: &str) -> io::Result<String> {
        if revision.is_empty() || revision.len() > 1024 {
            return Err(io::Error::other("invalid revision"));
        }
        run(
            &self.repo,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{revision}^{{commit}}"),
            ],
        )
        .await
    }

    pub(super) async fn check_branch(&self, name: &str) -> io::Result<()> {
        if !(1..=128).contains(&name.len())
            || name.starts_with('-')
            || run(&self.repo, &["check-ref-format", "--branch", name]).await? != name
        {
            return Err(io::Error::other("invalid branch"));
        }
        Ok(())
    }

    pub(super) async fn check_ref(&self, branch: &str, expected: &str) -> io::Result<()> {
        let reference = format!("refs/heads/{branch}");
        if run(&self.repo, &["show-ref", "--verify", "--hash", &reference]).await? != expected
            || run(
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

    pub(super) async fn verify(&self, tree: &Tree, origin: &Origin, head: &str) -> io::Result<()> {
        self.validate()?;
        tree.verify(&self.repo, &origin.branch, head).await?;
        if tree.origin()? != *origin {
            return Err(io::Error::other("checkout origin changed"));
        }
        if !origin.branch.is_empty() {
            self.check_ref(&origin.base, &origin.base_sha).await?;
        }
        run(
            &tree.path,
            &["merge-base", "--is-ancestor", &origin.base_sha, head],
        )
        .await?;
        Ok(())
    }

    pub(super) async fn inspect(&self, lease: &Lease) -> io::Result<Info> {
        self.verify(&lease.tree, &lease.origin, &lease.head).await?;
        Ok(Info {
            lease_id: lease.id.clone(),
            branch: lease.origin.branch.clone(),
            head: lease.head.clone(),
            base_sha: lease.origin.base_sha.clone(),
            clean: lease.tree.clean().await?,
            changed_paths: None,
            changes: None,
            staged_tree: None,
        })
    }

    pub(super) async fn status(&self, lease: &Lease) -> io::Result<Info> {
        let mut info = self.inspect(lease).await?;
        let records = run(
            &lease.tree.path,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--untracked-files=all",
            ],
        )
        .await?;
        let mut changes = Changes::default();
        for entry in records.split_terminator('\0') {
            let Some((code, path)) = entry.split_at_checked(3) else {
                return Err(io::Error::other("invalid Git status"));
            };
            if code == "?? " {
                changes.untracked.push(path.into());
            } else {
                if code.as_bytes()[0] != b' ' {
                    changes.staged.push(path.into());
                }
                if code.as_bytes()[1] != b' ' {
                    changes.unstaged.push(path.into());
                }
            }
        }
        info.clean = records.is_empty();
        info.changes = Some(changes);
        Ok(info)
    }

    pub(super) async fn discard_changes(
        &self,
        lease: &Lease,
        expected: &str,
        stop: &mut Stop,
    ) -> io::Result<Info> {
        if !lease.writable || lease.head != expected {
            return Err(io::Error::other("read-only lease or stale head"));
        }
        let changes = self.status(lease).await?.changes.unwrap();
        let path = &lease.tree.path;
        // Restoring a deleted file can overwrite an ignored replacement, even
        // though clean without -x would leave that replacement alone.
        let ignored = run(
            path,
            &[
                "ls-files",
                "-z",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
            ],
        )
        .await?;
        for name in ignored.split_terminator('\0') {
            let protected = Path::new(name);
            if changes
                .staged
                .iter()
                .chain(&changes.unstaged)
                .any(|file| protected.starts_with(file) || Path::new(file).starts_with(protected))
            {
                return Err(io::Error::other("ignored path blocks restore"));
            }
        }
        self.verify(&lease.tree, &lease.origin, expected).await?;
        stop.check()?;
        // Use the pre-discard ignore rules. Never move the branch or re-clean
        // after restoring a possibly different .gitignore.
        run(path, &["clean", "-fdq", "--", "."]).await?;
        if !changes.staged.is_empty() || !changes.unstaged.is_empty() {
            run(
                path,
                &[
                    "restore",
                    "--source",
                    expected,
                    "--staged",
                    "--worktree",
                    "--",
                    ".",
                ],
            )
            .await?;
        }
        let info = self.inspect(lease).await?;
        if !info.clean {
            return Err(io::Error::other("checkout still dirty after discard"));
        }
        Ok(info)
    }

    pub(super) async fn diff(&self, lease: &Lease) -> io::Result<Info> {
        let mut info = self.inspect(lease).await?;
        let paths = run(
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
        info.changed_paths = Some(paths.split_terminator('\0').map(str::to_owned).collect());
        Ok(info)
    }

    pub(super) async fn stage(
        &self,
        lease: &Lease,
        expected: &str,
        stop: &mut Stop,
    ) -> io::Result<String> {
        if !lease.writable || lease.head != expected {
            return Err(io::Error::other("read-only lease or stale head"));
        }
        self.verify(&lease.tree, &lease.origin, expected).await?;
        let path = &lease.tree.path;
        stop.check()?;
        run(path, &["add", "-A", "--", "."]).await?;
        run(path, &["write-tree"]).await
    }

    pub(super) async fn commit(
        &self,
        lease: &mut Lease,
        expected: String,
        expected_tree: Option<String>,
        message: String,
        stop: &mut Stop,
    ) -> io::Result<Info> {
        if message.trim().is_empty() || message.len() > 512 {
            return Err(io::Error::other("invalid commit message"));
        }
        let tree = self.stage(lease, &expected, stop).await?;
        if expected_tree.is_some_and(|id| id != tree) {
            return Err(io::Error::other("candidate tree changed"));
        }
        let path = &lease.tree.path;
        if run(path, &["rev-parse", "HEAD^{tree}"]).await? == tree {
            return Err(io::Error::other("nothing to commit"));
        }
        stop.check()?;
        let head = run(
            path,
            &["commit-tree", &tree, "-p", &expected, "-m", &message],
        )
        .await?;
        self.verify(&lease.tree, &lease.origin, &expected).await?;
        // Once retention starts, finish the HEAD update and settle the lease.
        stop.check()?;
        let reference = if lease.branch_lock.is_some() {
            format!("refs/heads/{}", lease.origin.branch)
        } else {
            // A detached commit must survive release and reflog expiry. The
            // application can later remove this content-addressed retention ref.
            run(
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
        run(
            path,
            &["update-ref", "--no-deref", &reference, &head, &expected],
        )
        .await?;
        lease.head = head;
        self.inspect(lease).await
    }

    pub(super) async fn publish(
        &self,
        lease: &Lease,
        branch: String,
        expected: String,
        stop: &mut Stop,
    ) -> io::Result<Info> {
        if lease.branch_lock.is_some() || !lease.writable {
            return Err(io::Error::other("expected a writable private lease"));
        }
        let _branch = self.branch_lock(&branch, stop).await?;
        let _guard = stop.wait(self.metadata_lock()).await??;
        self.check_ref(&branch, &expected).await?;
        let reference = format!("refs/heads/{branch}");
        let checkouts = run(&self.repo, &["worktree", "list", "--porcelain", "-z"]).await?;
        if checkouts
            .split('\0')
            .any(|line| line.strip_prefix("branch ") == Some(&reference))
        {
            return Err(io::Error::other("target branch checked out"));
        }
        let mut info = self.inspect(lease).await?;
        if !info.clean {
            return Err(io::Error::other("dirty candidate"));
        }
        run(
            &self.repo,
            &["merge-base", "--is-ancestor", &expected, &info.head],
        )
        .await?;
        stop.check()?;
        run(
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

    pub(super) async fn prune(
        &self,
        branch: String,
        head: String,
        stop: &mut Stop,
    ) -> io::Result<Info> {
        let _branch = self.branch_lock(&branch, stop).await?;
        let _guard = stop.wait(self.metadata_lock()).await??;
        let path = self.policy.root.join(component(&branch));
        let dir = directory(&path)?;
        let tree = Tree::open(&self.repo, path, dir)?;
        let origin = tree.origin()?;
        if origin.branch != branch {
            return Err(io::Error::other("wrong prune target"));
        }
        self.verify(&tree, &origin, &head).await?;
        if !tree.clean().await? {
            return Err(io::Error::other("dirty prune target"));
        }
        stop.check()?;
        run(
            &self.repo,
            &["worktree", "remove", "--", &git_path(&tree.path)?],
        )
        .await?;
        Ok(Info {
            lease_id: String::new(),
            branch,
            head,
            base_sha: String::new(),
            clean: true,
            changed_paths: None,
            changes: None,
            staged_tree: None,
        })
    }
}
