//! Typed `git` CLI client built on `cadre-sandbox::process::ConfinedChild`.
//!
//! Uses isolated environment variables, explicit `--` argument separation and
//! ref validation to prevent flag injection, monotonic timeout enforcement,
//! cooperative cancellation, and `tracing` instrumentation.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cadre_sandbox::process::{ConfinedChild, OutputCaptureOptions, ProcessSpawnRequest};
use cadre_sandbox::scratch::env_set;
use cadre_sandbox::types::TimeoutPolicy;
use serde::{Deserialize, Serialize};

use crate::cow::{canonical_path, normalize_lexical};
use crate::error::{CancellationToken, WorkspaceError};

/// Default maximum buffered stdout/stderr bytes per `git` invocation (64 MiB).
pub const GIT_MAX_BUFFER_BYTES: usize = 64 * 1024 * 1024;

/// Default total timeout per `git` invocation (60 seconds).
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Git commit author/committer identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitAuthor {
    /// Author and committer display name.
    pub name: String,
    /// Author and committer email address.
    pub email: String,
}

impl Default for CommitAuthor {
    fn default() -> Self {
        Self {
            name: "CADRE".to_owned(),
            email: "cadre@local".to_owned(),
        }
    }
}

/// Captured stdout/stderr from a successful `git` CLI command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    pub stdout: String,
    pub stderr: String,
}

/// Entry returned by [`GitClient::worktree_list`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    /// Worktree root directory path.
    pub path: PathBuf,
    /// Current `HEAD` commit SHA, if present.
    pub head: Option<String>,
    /// Checked-out branch ref (e.g., `refs/heads/main`), if attached.
    pub branch: Option<String>,
    /// Whether this entry is the bare repository itself.
    pub bare: bool,
    /// Whether this worktree is in detached HEAD state.
    pub detached: bool,
    /// Whether Git marks this worktree as prunable.
    pub prunable: bool,
}

/// Validate a commit reference (`HEAD`, SHA, branch/tag name, `HEAD~1`, etc.)
/// against flag injection and malformed input.
pub fn validate_commit_ref(commit_ref: &str) -> Result<(), WorkspaceError> {
    if commit_ref.is_empty()
        || commit_ref.starts_with('-')
        || commit_ref.contains("..")
        || commit_ref
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(WorkspaceError::InvalidRef(format!(
            "invalid commit ref: {commit_ref:?}"
        )));
    }
    Ok(())
}

/// Validate a Git branch name against flag injection and `git-check-ref-format` rules.
pub fn validate_branch_name(name: &str) -> Result<(), WorkspaceError> {
    if name.is_empty()
        || name == "@"
        || name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
        || name.contains('\\')
        || name.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '~' | '^' | ':' | '?' | '*' | '[')
        })
    {
        return Err(WorkspaceError::InvalidRef(format!(
            "invalid branch name: {name:?}"
        )));
    }

    for component in name.split('/') {
        let is_lock_suffix = Path::new(component)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"));
        if component.is_empty() || component.starts_with('.') || is_lock_suffix {
            return Err(WorkspaceError::InvalidRef(format!(
                "invalid branch name component {component:?} in {name:?}"
            )));
        }
    }

    Ok(())
}

/// Validate a resolved full commit object ID (40-char SHA-1 or 64-char SHA-256 hex).
pub fn validate_commit_sha(sha: &str) -> Result<(), WorkspaceError> {
    let valid_len = sha.len() == 40 || sha.len() == 64;
    if !valid_len || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(WorkspaceError::InvalidRef(format!(
            "expected full commit SHA (40 or 64 hex chars), got {sha:?}"
        )));
    }
    Ok(())
}

const fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

const STRIPPED_INHERITED_GIT_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

fn is_stripped_git_env_var(key: &str) -> bool {
    STRIPPED_INHERITED_GIT_ENV_VARS.iter().any(|&blocked| {
        #[cfg(windows)]
        {
            key.eq_ignore_ascii_case(blocked)
        }
        #[cfg(not(windows))]
        {
            key == blocked
        }
    })
}

fn create_isolated_git_env_from_iter<I>(
    base_env: I,
    extra: &BTreeMap<String, String>,
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut env = BTreeMap::new();
    for (k, v) in base_env {
        if is_stripped_git_env_var(&k) {
            continue;
        }
        env_set(&mut env, k, v);
    }
    env_set(
        &mut env,
        "GIT_CONFIG_GLOBAL".to_owned(),
        null_device().to_owned(),
    );
    env_set(&mut env, "GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned());
    env_set(&mut env, "GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned());
    env_set(&mut env, "GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
    for (k, v) in extra {
        env_set(&mut env, k.clone(), v.clone());
    }
    env
}

/// Build an isolated Git environment that strips inherited repository-redirecting
/// Git variables (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_COMMON_DIR`,
/// `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`) and disables
/// global/system config, optional locks, and interactive terminal prompts while
/// preserving `PATH` and OS baseline variables.
pub fn create_isolated_git_env(extra: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    create_isolated_git_env_from_iter(std::env::vars(), extra)
}

fn create_private_git_env() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for key in [
        "PATH",
        "SystemRoot",
        "WINDIR",
        "ComSpec",
        "PATHEXT",
        "SystemDrive",
        "TEMP",
        "TMP",
        "USERPROFILE",
    ] {
        if let Ok(val) = std::env::var(key) {
            env_set(&mut env, key.to_owned(), val);
        }
    }
    env_set(&mut env, "LC_ALL".to_owned(), "C".to_owned());
    env_set(&mut env, "GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned());
    env_set(
        &mut env,
        "GIT_CONFIG_GLOBAL".to_owned(),
        null_device().to_owned(),
    );
    env_set(
        &mut env,
        "GIT_NO_REPLACE_OBJECTS".to_owned(),
        "1".to_owned(),
    );
    env_set(&mut env, "GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned());
    env_set(&mut env, "GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
    env
}

/// Typed `git` CLI client backed by `cadre-sandbox`'s [`ConfinedChild`].
#[derive(Debug, Clone)]
pub struct GitClient {
    git_bin: String,
    timeout: TimeoutPolicy,
    max_buffer: usize,
    cancel: Option<CancellationToken>,
}

impl Default for GitClient {
    fn default() -> Self {
        Self::new()
    }
}

impl GitClient {
    /// Create a `GitClient` using `"git"` from `PATH` with default timeout and buffer limits.
    pub fn new() -> Self {
        Self {
            git_bin: "git".to_owned(),
            timeout: TimeoutPolicy {
                total: Some(DEFAULT_GIT_TIMEOUT),
                inactivity: None,
                progress: None,
            },
            max_buffer: GIT_MAX_BUFFER_BYTES,
            cancel: None,
        }
    }

    /// Override the `git` executable path or name.
    #[must_use]
    pub fn with_git_bin(mut self, git_bin: impl Into<String>) -> Self {
        self.git_bin = git_bin.into();
        self
    }

    /// Override the [`TimeoutPolicy`] applied to each `git` subprocess.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: TimeoutPolicy) -> Self {
        self.timeout = timeout;
        self
    }

    /// Attach a cooperative [`CancellationToken`] that cancels active `git` subprocesses.
    #[must_use]
    pub fn with_cancellation(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Return a cloned client with cooperative cancellation detached, suitable for
    /// bounded teardown and cleanup operations that must still complete after cancellation.
    #[must_use]
    pub fn without_cancellation(&self) -> Self {
        let mut cloned = self.clone();
        cloned.cancel = None;
        cloned
    }

    /// Run an arbitrary `git -C <cwd> <args...>` command with isolated Git environment.
    #[tracing::instrument(
        name = "workspace.git.run_in_cwd",
        level = "debug",
        skip(self, extra_env),
        fields(cwd = %cwd.display(), args = ?args)
    )]
    pub async fn run_in_cwd(
        &self,
        cwd: &Path,
        args: &[&str],
        extra_env: &BTreeMap<String, String>,
    ) -> Result<GitOutput, WorkspaceError> {
        let abs_cwd = normalize_lexical(cwd);
        let cwd_str = abs_cwd.to_string_lossy().into_owned();
        let mut full_args = Vec::with_capacity(args.len() + 2);
        full_args.push("-C".to_owned());
        full_args.push(cwd_str.clone());
        full_args.extend(args.iter().map(|s| (*s).to_owned()));

        let spawn_cwd = if abs_cwd.is_dir() {
            abs_cwd
        } else {
            std::env::temp_dir()
        };
        let command_desc = format!("git -C {cwd_str} {}", args.join(" "));
        let env = create_isolated_git_env(extra_env);
        self.exec_git(&spawn_cwd, full_args, env, None, &command_desc)
            .await
    }

    /// Run an arbitrary `git --git-dir=<git_dir> <args...>` command with isolated Git environment.
    #[tracing::instrument(
        name = "workspace.git.run_with_git_dir",
        level = "debug",
        skip(self, extra_env),
        fields(git_dir = %git_dir.display(), args = ?args)
    )]
    pub async fn run_with_git_dir(
        &self,
        git_dir: &Path,
        args: &[&str],
        extra_env: &BTreeMap<String, String>,
    ) -> Result<GitOutput, WorkspaceError> {
        let abs_git = normalize_lexical(git_dir);
        let git_arg = format!("--git-dir={}", abs_git.display());
        let mut full_args = Vec::with_capacity(args.len() + 1);
        full_args.push(git_arg.clone());
        full_args.extend(args.iter().map(|s| (*s).to_owned()));

        let spawn_cwd = if abs_git.is_dir() {
            abs_git
        } else {
            std::env::temp_dir()
        };
        let command_desc = format!("git {git_arg} {}", args.join(" "));
        let env = create_isolated_git_env(extra_env);
        self.exec_git(&spawn_cwd, full_args, env, None, &command_desc)
            .await
    }

    /// Run a `git -C <cwd> <args...>` command and return its numeric exit status (`0` on success).
    pub async fn run_status_code(&self, cwd: &Path, args: &[&str]) -> Result<i32, WorkspaceError> {
        match self.run_in_cwd(cwd, args, &BTreeMap::new()).await {
            Ok(_) => Ok(0),
            Err(WorkspaceError::GitFailed { exit_code, .. }) => Ok(exit_code.unwrap_or(1)),
            Err(other) => Err(other),
        }
    }

    /// Run a `git --git-dir=<git_dir> <args...>` command and return its numeric exit status.
    pub async fn run_git_dir_status_code(
        &self,
        git_dir: &Path,
        args: &[&str],
    ) -> Result<i32, WorkspaceError> {
        match self.run_with_git_dir(git_dir, args, &BTreeMap::new()).await {
            Ok(_) => Ok(0),
            Err(WorkspaceError::GitFailed { exit_code, .. }) => Ok(exit_code.unwrap_or(1)),
            Err(other) => Err(other),
        }
    }

    /// Resolve a repository working directory or bare `.git` directory into its canonical `.git` dir.
    ///
    /// Returns [`WorkspaceError::NotARepo`] if `repo_or_git_dir` does not exist or is not a Git repository.
    #[tracing::instrument(
        name = "workspace.git.resolve_git_dir",
        level = "debug",
        skip(self),
        fields(path = %repo_or_git_dir.display())
    )]
    pub async fn resolve_git_dir(&self, repo_or_git_dir: &Path) -> Result<PathBuf, WorkspaceError> {
        let abs = normalize_lexical(repo_or_git_dir);
        if !abs.is_dir() {
            return Err(WorkspaceError::NotARepo(format!(
                "path does not exist or is not a directory: {}",
                abs.display()
            )));
        }
        match self
            .run_in_cwd(&abs, &["rev-parse", "--absolute-git-dir"], &BTreeMap::new())
            .await
        {
            Ok(out) => {
                let resolved = PathBuf::from(out.stdout.trim());
                Ok(canonical_path(&resolved))
            }
            Err(WorkspaceError::GitFailed { stderr, .. }) => Err(WorkspaceError::NotARepo(
                format!("{}: {stderr}", abs.display()),
            )),
            Err(other) => Err(other),
        }
    }

    /// Resolve `commit_ref` against `git_dir` to a full commit SHA (`<ref>^{commit}`).
    pub async fn rev_parse_commit(
        &self,
        git_dir: &Path,
        commit_ref: &str,
    ) -> Result<String, WorkspaceError> {
        validate_commit_ref(commit_ref)?;
        let peeled = format!("{commit_ref}^{{commit}}");
        let out = self
            .run_with_git_dir(
                git_dir,
                &["rev-parse", "--verify", &peeled],
                &BTreeMap::new(),
            )
            .await?;
        let sha = out.stdout.trim().to_owned();
        validate_commit_sha(&sha)?;
        Ok(sha)
    }

    /// Return the current `HEAD` commit SHA in `cwd`.
    pub async fn current_head(&self, cwd: &Path) -> Result<String, WorkspaceError> {
        let out = self
            .run_in_cwd(cwd, &["rev-parse", "HEAD"], &BTreeMap::new())
            .await?;
        let sha = out.stdout.trim().to_owned();
        validate_commit_sha(&sha)?;
        Ok(sha)
    }

    /// Returns `true` iff local branch `refs/heads/<branch_name>` exists in `git_dir`.
    pub async fn branch_exists(
        &self,
        git_dir: &Path,
        branch_name: &str,
    ) -> Result<bool, WorkspaceError> {
        validate_branch_name(branch_name)?;
        let full_ref = format!("refs/heads/{branch_name}");
        let code = self
            .run_git_dir_status_code(
                git_dir,
                &["show-ref", "--verify", "--quiet", "--", &full_ref],
            )
            .await?;
        Ok(code == 0)
    }

    /// Add a detached worktree at `checkout_path` pointing to `commit_sha`.
    pub async fn worktree_add_detached(
        &self,
        git_dir: &Path,
        checkout_path: &Path,
        commit_sha: &str,
        no_checkout: bool,
    ) -> Result<(), WorkspaceError> {
        validate_commit_sha(commit_sha)?;
        let path_str = normalize_lexical(checkout_path)
            .to_string_lossy()
            .into_owned();
        let mut args = vec!["worktree", "add", "--detach"];
        if no_checkout {
            args.push("--no-checkout");
        }
        args.push("--force");
        args.push(&path_str);
        args.push(commit_sha);
        self.run_with_git_dir(git_dir, &args, &BTreeMap::new())
            .await?;
        Ok(())
    }

    /// Add a worktree creating a new branch `branch_name` at `commit_sha`.
    pub async fn worktree_add_new_branch(
        &self,
        git_dir: &Path,
        checkout_path: &Path,
        branch_name: &str,
        commit_sha: &str,
        no_checkout: bool,
    ) -> Result<(), WorkspaceError> {
        validate_branch_name(branch_name)?;
        validate_commit_sha(commit_sha)?;
        let path_str = normalize_lexical(checkout_path)
            .to_string_lossy()
            .into_owned();
        let mut args = vec!["worktree", "add"];
        if no_checkout {
            args.push("--no-checkout");
        }
        args.push("-b");
        args.push(branch_name);
        args.push(&path_str);
        args.push(commit_sha);
        self.run_with_git_dir(git_dir, &args, &BTreeMap::new())
            .await?;
        Ok(())
    }

    /// Add a worktree checking out an already-existing branch `branch_name`.
    pub async fn worktree_add_existing_branch(
        &self,
        git_dir: &Path,
        checkout_path: &Path,
        branch_name: &str,
        no_checkout: bool,
    ) -> Result<(), WorkspaceError> {
        validate_branch_name(branch_name)?;
        let path_str = normalize_lexical(checkout_path)
            .to_string_lossy()
            .into_owned();
        let mut args = vec!["worktree", "add"];
        if no_checkout {
            args.push("--no-checkout");
        }
        args.push(&path_str);
        args.push(branch_name);
        self.run_with_git_dir(git_dir, &args, &BTreeMap::new())
            .await?;
        Ok(())
    }

    /// Remove a registered Git worktree.
    pub async fn worktree_remove(
        &self,
        git_dir: &Path,
        checkout_path: &Path,
        force: bool,
    ) -> Result<(), WorkspaceError> {
        let path_str = normalize_lexical(checkout_path)
            .to_string_lossy()
            .into_owned();
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        args.push(&path_str);
        self.run_with_git_dir(git_dir, &args, &BTreeMap::new())
            .await?;
        Ok(())
    }

    /// Prune stale worktree administrative metadata in `git_dir`.
    pub async fn worktree_prune(&self, git_dir: &Path) -> Result<(), WorkspaceError> {
        self.run_with_git_dir(git_dir, &["worktree", "prune"], &BTreeMap::new())
            .await?;
        Ok(())
    }

    /// List all worktrees registered under `git_dir` (`git worktree list --porcelain`).
    pub async fn worktree_list(&self, git_dir: &Path) -> Result<Vec<WorktreeInfo>, WorkspaceError> {
        let out = self
            .run_with_git_dir(
                git_dir,
                &["worktree", "list", "--porcelain"],
                &BTreeMap::new(),
            )
            .await?;
        Ok(parse_worktree_list_porcelain(&out.stdout))
    }

    /// Materialize the tree of `commit_sha` into `work_tree` using a throwaway `index_file`.
    pub async fn checkout_tree_to_dir(
        &self,
        git_dir: &Path,
        work_tree: &Path,
        index_file: &Path,
        commit_sha: &str,
    ) -> Result<(), WorkspaceError> {
        validate_commit_sha(commit_sha)?;
        let work_tree_arg = format!("--work-tree={}", normalize_lexical(work_tree).display());
        let mut extra = BTreeMap::new();
        extra.insert(
            "GIT_INDEX_FILE".to_owned(),
            normalize_lexical(index_file).to_string_lossy().into_owned(),
        );
        self.run_with_git_dir(
            git_dir,
            &[&work_tree_arg, "checkout", "--force", commit_sha, "--", "."],
            &extra,
        )
        .await?;
        Ok(())
    }

    /// Refresh the worktree index to match `commit_sha` after a copy-on-write seed clone.
    pub async fn reset_mixed(&self, cwd: &Path, commit_sha: &str) -> Result<(), WorkspaceError> {
        validate_commit_sha(commit_sha)?;
        self.run_in_cwd(
            cwd,
            &["reset", "--mixed", "--quiet", commit_sha],
            &BTreeMap::new(),
        )
        .await?;
        Ok(())
    }

    /// Populate working tree files from `HEAD` (`git checkout --force HEAD`).
    pub async fn checkout_force_head(&self, cwd: &Path) -> Result<(), WorkspaceError> {
        self.run_in_cwd(cwd, &["checkout", "--force", "HEAD"], &BTreeMap::new())
            .await?;
        Ok(())
    }

    /// Force-delete a local branch (`git branch -D -- <branch_name>`).
    pub async fn delete_branch(
        &self,
        git_dir: &Path,
        branch_name: &str,
    ) -> Result<(), WorkspaceError> {
        validate_branch_name(branch_name)?;
        self.run_with_git_dir(
            git_dir,
            &["branch", "-D", "--", branch_name],
            &BTreeMap::new(),
        )
        .await?;
        Ok(())
    }

    /// Return `git status --porcelain` output for `cwd`.
    pub async fn status_porcelain(&self, cwd: &Path) -> Result<String, WorkspaceError> {
        let out = self
            .run_in_cwd(cwd, &["status", "--porcelain"], &BTreeMap::new())
            .await?;
        Ok(out.stdout)
    }

    /// Returns `true` iff the index in `cwd` has staged changes (`git diff --cached --quiet`).
    pub async fn has_staged_changes(&self, cwd: &Path) -> Result<bool, WorkspaceError> {
        match self
            .run_in_cwd(cwd, &["diff", "--cached", "--quiet"], &BTreeMap::new())
            .await
        {
            Ok(_) => Ok(false),
            Err(WorkspaceError::GitFailed {
                exit_code: Some(1), ..
            }) => Ok(true),
            Err(other) => Err(other),
        }
    }

    /// Stage all tracked and untracked changes (`git add -A`).
    pub async fn add_all(&self, cwd: &Path) -> Result<(), WorkspaceError> {
        self.run_in_cwd(cwd, &["add", "-A"], &BTreeMap::new())
            .await?;
        Ok(())
    }

    /// Unstage a single pathspec (`git reset HEAD -- <rel_path>`).
    pub async fn reset_head_path(&self, cwd: &Path, rel_path: &str) -> Result<(), WorkspaceError> {
        self.run_in_cwd(cwd, &["reset", "HEAD", "--", rel_path], &BTreeMap::new())
            .await?;
        Ok(())
    }

    /// Create a commit in `cwd` with `message` and `author`, returning the new `HEAD` SHA.
    pub async fn commit(
        &self,
        cwd: &Path,
        message: &str,
        author: &CommitAuthor,
    ) -> Result<String, WorkspaceError> {
        let mut extra = BTreeMap::new();
        extra.insert("GIT_AUTHOR_NAME".to_owned(), author.name.clone());
        extra.insert("GIT_AUTHOR_EMAIL".to_owned(), author.email.clone());
        extra.insert("GIT_COMMITTER_NAME".to_owned(), author.name.clone());
        extra.insert("GIT_COMMITTER_EMAIL".to_owned(), author.email.clone());
        self.run_in_cwd(cwd, &["commit", "-m", message], &extra)
            .await?;
        self.current_head(cwd).await
    }

    /// Construct a completely isolated single-commit bare repository at `<sandbox_root>/repo.git`
    /// containing ONLY the objects reachable from `commit_sha` (shallow boundary, no alternates,
    /// no parent commits, no sibling refs).
    #[tracing::instrument(
        name = "workspace.git.init_isolated_commit",
        level = "debug",
        skip(self),
        fields(
            source_git_dir = %source_git_dir.display(),
            sandbox_root = %sandbox_root.display(),
            commit_sha = %commit_sha
        )
    )]
    pub async fn init_isolated_commit(
        &self,
        source_git_dir: &Path,
        sandbox_root: &Path,
        commit_sha: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        validate_commit_sha(commit_sha)?;

        let abs_source = normalize_lexical(source_git_dir);
        let abs_sandbox = normalize_lexical(sandbox_root);
        let private_git_dir = abs_sandbox.join("repo.git");
        let object_format = if commit_sha.len() == 64 {
            "sha256"
        } else {
            "sha1"
        };

        let format_flag = format!("--object-format={object_format}");
        let private_git_str = private_git_dir.to_string_lossy().into_owned();
        self.run_private_git(
            &abs_sandbox,
            &[
                "init",
                "--bare",
                "--quiet",
                "--template=",
                &format_flag,
                &private_git_str,
            ],
            None,
        )
        .await?;

        let info_dir = private_git_dir.join("info");
        tokio::task::spawn_blocking({
            let info_dir = info_dir.clone();
            move || -> Result<(), WorkspaceError> {
                fs::create_dir_all(&info_dir).map_err(|err| {
                    WorkspaceError::io(format!("failed to create {}", info_dir.display()), &err)
                })?;
                fs::write(
                    info_dir.join("attributes"),
                    b"* -text -eol -filter -ident -working-tree-encoding\n",
                )
                .map_err(|err| WorkspaceError::io("failed to write isolated git attributes", &err))
            }
        })
        .await
        .map_err(|err| {
            WorkspaceError::IoError(format!("isolated repo info task failed: {err}"))
        })??;

        let source_git_flag = format!("--git-dir={}", abs_source.display());
        let ids_out = self
            .run_private_git(
                &abs_sandbox,
                &[
                    &source_git_flag,
                    "rev-list",
                    "--objects",
                    "--no-walk",
                    "--no-object-names",
                    "--missing=error",
                    commit_sha,
                ],
                None,
            )
            .await?;

        let pack_prefix = private_git_dir
            .join("objects")
            .join("pack")
            .join("pack")
            .to_string_lossy()
            .into_owned();
        self.run_private_git(
            &abs_sandbox,
            &[
                &source_git_flag,
                "pack-objects",
                "--quiet",
                "--no-reuse-delta",
                &pack_prefix,
            ],
            Some(ids_out.stdout.into_bytes()),
        )
        .await?;

        let shallow_path = private_git_dir.join("shallow");
        let shallow_content = format!("{commit_sha}\n");
        tokio::task::spawn_blocking(move || {
            fs::write(&shallow_path, shallow_content.as_bytes()).map_err(|err| {
                WorkspaceError::io(format!("failed to write {}", shallow_path.display()), &err)
            })
        })
        .await
        .map_err(|err| WorkspaceError::IoError(format!("isolated shallow task failed: {err}")))??;

        Ok(private_git_dir)
    }

    async fn run_private_git(
        &self,
        cwd: &Path,
        args: &[&str],
        stdin: Option<Vec<u8>>,
    ) -> Result<GitOutput, WorkspaceError> {
        let null_dev = null_device();
        let hooks_cfg = format!("core.hooksPath={null_dev}");
        let attrs_cfg = format!("core.attributesFile={null_dev}");
        let mut full_args = vec![
            "-c".to_owned(),
            hooks_cfg,
            "-c".to_owned(),
            attrs_cfg,
            "-c".to_owned(),
            "core.fsync=all".to_owned(),
            "-c".to_owned(),
            "core.fsyncMethod=fsync".to_owned(),
            "-c".to_owned(),
            "core.commitGraph=false".to_owned(),
            "-c".to_owned(),
            "core.fsmonitor=false".to_owned(),
            "-c".to_owned(),
            "maintenance.auto=false".to_owned(),
            "-c".to_owned(),
            "gc.auto=0".to_owned(),
        ];
        full_args.extend(args.iter().map(|s| (*s).to_owned()));

        let command_desc = format!("git (private) {}", args.join(" "));
        let env = create_private_git_env();
        self.exec_git(cwd, full_args, env, stdin, &command_desc)
            .await
    }

    async fn exec_git(
        &self,
        cwd: &Path,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        stdin: Option<Vec<u8>>,
        command_desc: &str,
    ) -> Result<GitOutput, WorkspaceError> {
        if let Some(ref cancel) = self.cancel {
            cancel.check(command_desc)?;
        }

        let child = ConfinedChild::spawn(ProcessSpawnRequest {
            command: self.git_bin.clone(),
            args,
            cwd: cwd.to_path_buf(),
            env,
            timeout: Some(self.timeout),
            kill_grace: None,
            #[cfg(unix)]
            inherited_fds: Vec::new(),
            process_group: None,
        })?;

        let cancel_watcher = self.cancel.as_ref().map(|token| {
            let token = token.clone();
            let progress = child.progress_handle();
            let reason = format!("git command cancelled: {command_desc}");
            tokio::spawn(async move {
                token.cancelled().await;
                progress.cancel(Some(reason));
            })
        });

        let result = child
            .wait_with_output(OutputCaptureOptions {
                stdin,
                max_buffer: Some(self.max_buffer),
                is_progress: None,
                on_output: None,
            })
            .await;

        if let Some(handle) = cancel_watcher {
            handle.abort();
        }

        let result = result?;
        if result.timed_out {
            return Err(WorkspaceError::Timeout(format!(
                "git command timed out ({command_desc})"
            )));
        }
        if result.cancelled {
            return Err(WorkspaceError::Cancelled(
                result
                    .cancel_reason
                    .unwrap_or_else(|| format!("git command cancelled ({command_desc})")),
            ));
        }
        if result.exit_code != 0 {
            let exit_code = if result.signal.is_some() {
                None
            } else {
                Some(result.exit_code)
            };
            return Err(WorkspaceError::git_failed(
                command_desc,
                exit_code,
                result.stderr,
            ));
        }

        Ok(GitOutput {
            stdout: result.stdout,
            stderr: result.stderr,
        })
    }
}

fn parse_worktree_list_porcelain(stdout: &str) -> Vec<WorktreeInfo> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeInfo> = None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(item) = current.take() {
                entries.push(item);
            }
            continue;
        }
        if let Some(path_str) = line.strip_prefix("worktree ") {
            if let Some(item) = current.take() {
                entries.push(item);
            }
            current = Some(WorktreeInfo {
                path: PathBuf::from(path_str),
                head: None,
                branch: None,
                bare: false,
                detached: false,
                prunable: false,
            });
        } else if let Some(ref mut item) = current {
            if let Some(head) = line.strip_prefix("HEAD ") {
                item.head = Some(head.to_owned());
            } else if let Some(branch) = line.strip_prefix("branch ") {
                item.branch = Some(branch.to_owned());
            } else if line == "bare" {
                item.bare = true;
            } else if line == "detached" {
                item.detached = true;
            } else if line == "prunable" || line.starts_with("prunable ") {
                item.prunable = true;
            }
        }
    }
    if let Some(item) = current.take() {
        entries.push(item);
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cow::remove_tree_sync;

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        canonical_path(&dir)
    }

    async fn init_test_repo(client: &GitClient, dir: &Path) -> String {
        fs::create_dir_all(dir).unwrap();
        client
            .run_in_cwd(dir, &["init", "-b", "main"], &BTreeMap::new())
            .await
            .unwrap();
        fs::write(dir.join("README.md"), b"hello\n").unwrap();
        client.add_all(dir).await.unwrap();
        client
            .commit(dir, "init", &CommitAuthor::default())
            .await
            .unwrap()
    }

    #[test]
    fn ref_and_branch_validation_blocks_flag_injection() {
        for bad_ref in [
            "",
            "-b",
            "--upload-pack=evil",
            "main..other",
            "has space",
            "has\nnewline",
            "bad\0nul",
        ] {
            let err = validate_commit_ref(bad_ref).unwrap_err();
            assert_eq!(err.code(), "WORKSPACE_INVALID_REF");
        }
        assert!(validate_commit_ref("HEAD").is_ok());
        assert!(validate_commit_ref("HEAD~1").is_ok());
        assert!(validate_commit_ref("main").is_ok());

        for bad_branch in [
            "",
            "@",
            "-flag",
            "--detach",
            "/leading",
            "trailing/",
            "trailing.",
            "a..b",
            "a//b",
            "a@{0}",
            "feat/foo.lock",
            "feat/.hidden",
            "has space",
            "bad~1",
            "bad^2",
            "bad:ref",
        ] {
            let err = validate_branch_name(bad_branch).unwrap_err();
            assert_eq!(err.code(), "WORKSPACE_INVALID_REF");
        }
        assert!(validate_branch_name("main").is_ok());
        assert!(validate_branch_name("feat/workspace-v1.0").is_ok());
    }

    #[tokio::test]
    async fn git_client_resolves_repo_rejects_non_repo_and_lists_worktrees() {
        let root = make_temp_dir("cadre-git-client");
        let client = GitClient::new();

        // Non-repo returns WORKSPACE_NOT_A_REPO
        let non_repo = root.join("not-a-repo");
        fs::create_dir_all(&non_repo).unwrap();
        assert_eq!(
            client.resolve_git_dir(&non_repo).await.unwrap_err().code(),
            "WORKSPACE_NOT_A_REPO"
        );
        assert_eq!(
            client
                .resolve_git_dir(&root.join("missing"))
                .await
                .unwrap_err()
                .code(),
            "WORKSPACE_NOT_A_REPO"
        );

        // Failing git command wraps error in WORKSPACE_GIT_FAILED
        let err = client
            .run_in_cwd(&non_repo, &["rev-parse", "HEAD"], &BTreeMap::new())
            .await
            .unwrap_err();
        assert_eq!(err.code(), "WORKSPACE_GIT_FAILED");
        assert_ne!(
            client
                .run_status_code(&non_repo, &["rev-parse", "HEAD"])
                .await
                .unwrap(),
            0
        );

        // Valid repo operations
        let repo = root.join("repo");
        let head = init_test_repo(&client, &repo).await;
        let git_dir = client.resolve_git_dir(&repo).await.unwrap();
        assert_eq!(
            client.rev_parse_commit(&git_dir, "HEAD").await.unwrap(),
            head
        );
        assert!(client.branch_exists(&git_dir, "main").await.unwrap());
        assert!(!client.branch_exists(&git_dir, "nope").await.unwrap());

        let worktrees = client.worktree_list(&git_dir).await.unwrap();
        assert_eq!(worktrees.len(), 1);
        assert_eq!(worktrees[0].head.as_deref(), Some(head.as_str()));
        assert_eq!(worktrees[0].branch.as_deref(), Some("refs/heads/main"));

        // Flag-injection attempts rejected before invoking git
        assert_eq!(
            client
                .rev_parse_commit(&git_dir, "--all")
                .await
                .unwrap_err()
                .code(),
            "WORKSPACE_INVALID_REF"
        );
        assert_eq!(
            client
                .branch_exists(&git_dir, "--delete")
                .await
                .unwrap_err()
                .code(),
            "WORKSPACE_INVALID_REF"
        );

        let _ = remove_tree_sync(&root);
    }

    #[tokio::test]
    async fn init_isolated_commit_creates_single_commit_shallow_repo_without_history() {
        let root = make_temp_dir("cadre-git-isolated");
        let client = GitClient::new();
        let repo = root.join("repo");
        let _c1 = init_test_repo(&client, &repo).await;

        fs::write(repo.join("README.md"), b"second commit\n").unwrap();
        client.add_all(&repo).await.unwrap();
        let c2 = client
            .commit(&repo, "second", &CommitAuthor::default())
            .await
            .unwrap();

        let source_git_dir = client.resolve_git_dir(&repo).await.unwrap();
        let sandbox = root.join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();

        let private_git = client
            .init_isolated_commit(&source_git_dir, &sandbox, &c2)
            .await
            .unwrap();
        assert!(!private_git.join("objects/info/alternates").exists());
        assert_eq!(
            fs::read_to_string(private_git.join("shallow")).unwrap(),
            format!("{c2}\n")
        );

        // History inside isolated repo has ONLY 1 commit (c2) and cannot see parent c1.
        let count_out = client
            .run_with_git_dir(
                &private_git,
                &["rev-list", "--count", &c2],
                &BTreeMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(count_out.stdout.trim(), "1");

        let _ = remove_tree_sync(&root);
    }

    #[test]
    fn create_isolated_git_env_strips_inherited_redirect_vars_and_applies_extra() {
        let base = vec![
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("GIT_DIR".to_owned(), "/poisoned/.git".to_owned()),
            ("GIT_WORK_TREE".to_owned(), "/poisoned/wt".to_owned()),
            ("GIT_INDEX_FILE".to_owned(), "/poisoned/index".to_owned()),
            ("GIT_COMMON_DIR".to_owned(), "/poisoned/common".to_owned()),
            (
                "GIT_OBJECT_DIRECTORY".to_owned(),
                "/poisoned/objects".to_owned(),
            ),
            (
                "GIT_ALTERNATE_OBJECT_DIRECTORIES".to_owned(),
                "/poisoned/alt".to_owned(),
            ),
            #[cfg(windows)]
            ("git_dir".to_owned(), r"C:\poisoned\.git".to_owned()),
            #[cfg(windows)]
            ("Git_Work_Tree".to_owned(), r"C:\poisoned\wt".to_owned()),
        ];

        let isolated = create_isolated_git_env_from_iter(base.clone(), &BTreeMap::new());
        for forbidden in STRIPPED_INHERITED_GIT_ENV_VARS {
            assert!(
                !isolated.keys().any(|k| k.eq_ignore_ascii_case(forbidden)),
                "inherited {forbidden} must be stripped from isolated git env"
            );
        }
        assert_eq!(
            isolated.get("PATH").map(String::as_str),
            Some("/usr/bin:/bin")
        );
        assert_eq!(
            isolated.get("GIT_CONFIG_NOSYSTEM").map(String::as_str),
            Some("1")
        );

        // Explicit `extra` overrides (such as `GIT_INDEX_FILE` for `checkout_tree_to_dir`)
        // must still be honored after stripping inherited vars.
        let extra = BTreeMap::from([("GIT_INDEX_FILE".to_owned(), "/tmp/custom-index".to_owned())]);
        let with_extra = create_isolated_git_env_from_iter(base, &extra);
        assert_eq!(
            with_extra.get("GIT_INDEX_FILE").map(String::as_str),
            Some("/tmp/custom-index")
        );
        assert!(!with_extra.contains_key("GIT_DIR"));
    }

    /// Child-process worker invoked by `git_client_ignores_poisoned_inherited_git_dir_env`.
    #[test]
    #[ignore = "helper entry point spawned by git_client_ignores_poisoned_inherited_git_dir_env"]
    fn git_env_isolation_worker() {
        let Ok(repo_dir) = std::env::var("CADRE_GIT_ENV_TEST_REPO") else {
            return;
        };
        let expected_head = std::env::var("CADRE_GIT_ENV_TEST_HEAD").unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let client = GitClient::new();
            let repo = PathBuf::from(repo_dir);
            let git_dir = client.resolve_git_dir(&repo).await.unwrap();
            let head = client.rev_parse_commit(&git_dir, "HEAD").await.unwrap();
            assert_eq!(head, expected_head);
            let status = client.status_porcelain(&repo).await.unwrap();
            assert_eq!(status.trim(), "");
        });
    }

    #[tokio::test]
    async fn git_client_ignores_poisoned_inherited_git_dir_env() {
        let root = make_temp_dir("cadre-git-env-iso");
        let repo = root.join("repo");
        let client = GitClient::new();
        let head = init_test_repo(&client, &repo).await;

        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new(&exe)
            .args([
                "--exact",
                "git::tests::git_env_isolation_worker",
                "--ignored",
                "--nocapture",
            ])
            .env("CADRE_GIT_ENV_TEST_REPO", &repo)
            .env("CADRE_GIT_ENV_TEST_HEAD", &head)
            .env("GIT_DIR", root.join("poisoned-nonexistent.git"))
            .env("GIT_WORK_TREE", root.join("poisoned-worktree"))
            .env("GIT_INDEX_FILE", root.join("poisoned-index"))
            .env("GIT_COMMON_DIR", root.join("poisoned-common"))
            .env("GIT_OBJECT_DIRECTORY", root.join("poisoned-objects"))
            .env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                root.join("poisoned-alt"),
            )
            .status()
            .expect("failed to spawn git env isolation worker");
        assert!(
            status.success(),
            "GitClient must succeed even when parent process has poisoned GIT_DIR/GIT_* vars"
        );

        let _ = remove_tree_sync(&root);
    }
}
