//! Unified `GitWorkspace` and RAII `WorkspaceLease` API.
//!
//! Consolidates detached leases, resumable branch checkouts, and isolated
//! single-commit private repositories behind a single [`GitWorkspace::checkout`]
//! entry point backed by OS file locks and Copy-on-Write commit/build seeds.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cadre_sandbox::types::TimeoutPolicy;
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;
use uuid::Uuid;

use crate::cow::{
    CloneOptions, CowFs, DEFAULT_CLONE_TIMEOUT, ReflinkMode, SeedApplyOptions, SeedCache,
    SeedPromoteOptions, canonical_path, canonicalize_deepest_ancestor, normalize_lexical,
    remove_tree_sync,
};
use crate::error::{CancellationToken, WorkspaceError};
use crate::git::{
    CommitAuthor, DEFAULT_GIT_TIMEOUT, GitClient, validate_branch_name, validate_commit_ref,
};
use crate::lock::{AsyncFileLock, LockOptions};

const COMMIT_SEED_NAMESPACE: &str = "commits";

/// Bounded lock acquisition timeout used by teardown/cleanup paths so cleanup
/// still runs reliably after a workspace cancellation token fires without hanging.
const CLEANUP_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Strategy used to populate a Git worktree working tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckoutStrategy {
    /// Attempt copy-on-write commit-seed acceleration first and fall back transparently
    /// to standard `git worktree add` if copy-on-write is unavailable.
    #[default]
    Auto,
    /// Require copy-on-write commit-seed acceleration; fail if native copy-on-write fails.
    CowSeed,
    /// Always use standard `git worktree add` without commit-seed cloning.
    GitWorktree,
}

/// Optional build-cache seed hydrated alongside a checked-out workspace lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedSpec {
    /// Namespace inside the build [`SeedCache`] (e.g., `"cargo"`, `"node"`).
    pub namespace: String,
    /// Content-addressed key inside `namespace`.
    pub key: String,
    /// Optional environment variable name set on the lease to point to the hydrated cache dir.
    pub env_var: Option<String>,
    /// Optional relative paths stripped after hydrating the seed.
    pub strip_paths: Vec<String>,
}

/// Unified checkout mode accepted by [`GitWorkspace::checkout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckoutMode {
    /// Disposable detached-HEAD worktree checked out at `commit`.
    Detached {
        /// Commit SHA, branch, tag, or ref resolved via `rev-parse --verify <commit>^{commit}`.
        commit: String,
        /// Optional lease identifier (`^[A-Za-z0-9._-]+$`). Generated automatically when `None`.
        lease_id: Option<String>,
        /// Optional build-cache seed hydrated into `<lease_root>/cache`.
        seed: Option<SeedSpec>,
    },
    /// Persistent or resumable branch-backed worktree.
    Branch {
        /// Target branch name (validated against flag injection and Git ref rules).
        name: String,
        /// Starting ref when creating a new branch (defaults to `"HEAD"`).
        base_ref: Option<String>,
        /// Reuse an existing worktree directory and branch when both already exist.
        resume: bool,
        /// Optional explicit worktree directory path.
        worktree_path: Option<PathBuf>,
        /// Optional build-cache seed hydrated into `<worktree_parent>/cache-<branch>` or sibling cache dir.
        seed: Option<SeedSpec>,
    },
    /// Completely isolated single-commit private Git repository with NO parent `.git`
    /// object store or alternates reference, plus `.git` pointer tamper verification.
    IsolatedCommit {
        /// Commit SHA, branch, tag, or ref to materialize as a single shallow commit.
        commit: String,
        /// Optional build-cache seed hydrated into `<sandbox_root>/cache`.
        seed: Option<SeedSpec>,
    },
}

/// Configuration for [`GitWorkspace`].
#[derive(Debug, Clone)]
pub struct GitWorkspaceConfig {
    /// Path to the source Git repository working tree or bare `.git` directory.
    pub repo_root: PathBuf,
    /// Persistent state directory where OS lockfiles, worktrees, and seed caches live.
    pub state_dir: PathBuf,
    /// Optional explicit directory under which run worktrees are created
    /// (defaults to `<state_dir>/worktrees/<run_id>`).
    pub worktrees_root: Option<PathBuf>,
    /// Run identifier isolating sibling runs under `<state_dir>/worktrees/<run_id>`.
    pub run_id: Option<String>,
    /// Worktree checkout acceleration strategy (default: [`CheckoutStrategy::Auto`]).
    pub checkout_strategy: CheckoutStrategy,
    /// Optional custom build-cache [`SeedCache`] (defaults to `<state_dir>/cache-seeds`).
    pub build_seed_cache: Option<SeedCache>,
    /// Default commit author for [`WorkspaceLease::commit_changes`].
    pub default_author: CommitAuthor,
    /// Timeout policy applied to `git` subprocesses.
    pub git_timeout: TimeoutPolicy,
    /// Timeout applied to copy-on-write clone operations.
    pub cow_timeout: Option<Duration>,
    /// Optional cooperative cancellation token propagated to locks, copy-on-write, and git operations.
    pub cancel: Option<CancellationToken>,
}

impl GitWorkspaceConfig {
    /// Create a workspace configuration with sensible defaults for `repo_root` and `state_dir`.
    pub fn new(repo_root: impl Into<PathBuf>, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
            state_dir: state_dir.into(),
            worktrees_root: None,
            run_id: None,
            checkout_strategy: CheckoutStrategy::Auto,
            build_seed_cache: None,
            default_author: CommitAuthor::default(),
            git_timeout: TimeoutPolicy {
                total: Some(DEFAULT_GIT_TIMEOUT),
                inactivity: None,
                progress: None,
            },
            cow_timeout: Some(DEFAULT_CLONE_TIMEOUT),
            cancel: None,
        }
    }

    /// Set a custom run identifier.
    #[must_use]
    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    /// Override the root directory under which worktree leases are provisioned.
    #[must_use]
    pub fn with_worktrees_root(mut self, worktrees_root: impl Into<PathBuf>) -> Self {
        self.worktrees_root = Some(worktrees_root.into());
        self
    }

    /// Set the checkout strategy (`Auto`, `CowSeed`, or `GitWorktree`).
    #[must_use]
    pub const fn with_checkout_strategy(mut self, strategy: CheckoutStrategy) -> Self {
        self.checkout_strategy = strategy;
        self
    }

    /// Supply an explicit build-cache [`SeedCache`].
    #[must_use]
    pub fn with_build_seed_cache(mut self, cache: SeedCache) -> Self {
        self.build_seed_cache = Some(cache);
        self
    }

    /// Set the default commit author for [`WorkspaceLease::commit_changes`].
    #[must_use]
    pub fn with_default_author(mut self, author: CommitAuthor) -> Self {
        self.default_author = author;
        self
    }

    /// Set the timeout policy for `git` subprocesses.
    #[must_use]
    pub const fn with_git_timeout(mut self, timeout: TimeoutPolicy) -> Self {
        self.git_timeout = timeout;
        self
    }

    /// Set the timeout for copy-on-write clone operations.
    #[must_use]
    pub const fn with_cow_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.cow_timeout = timeout;
        self
    }

    /// Attach a cooperative [`CancellationToken`].
    #[must_use]
    pub fn with_cancellation(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// Options controlling [`GitWorkspace::prune_orphans`].
#[derive(Debug, Clone, Default)]
pub struct PruneOrphansOptions {
    /// Also remove `branch-*` worktree directories (default: `false`, preserving resumable branches).
    pub include_branches: bool,
    /// Optional minimum age: only prune orphan directories whose mtime is older than `max_age`.
    /// When `None`, all non-active orphans are pruned immediately.
    pub max_age: Option<Duration>,
}

/// Options controlling [`GitWorkspace::dispose`].
#[derive(Debug, Clone, Default)]
pub struct DisposeOptions {
    /// Also remove persistent seed caches (`checkout-seeds/`, `cache-seeds/`) and lockfiles
    /// under `state_dir` (default: `false`).
    pub remove_seeds: bool,
}

#[derive(Debug)]
struct WorkspaceInner {
    repo_root: PathBuf,
    state_dir: PathBuf,
    locks_dir: PathBuf,
    run_id: String,
    worktrees_root: PathBuf,
    strategy: CheckoutStrategy,
    default_author: CommitAuthor,
    git: GitClient,
    cow_timeout: Option<Duration>,
    cancel: Option<CancellationToken>,
    explicit_build_cache: Option<SeedCache>,
    resolved_git_dir: OnceCell<PathBuf>,
    commit_seed_cache: OnceCell<SeedCache>,
    build_seed_cache: OnceCell<SeedCache>,
    active_entries: Mutex<HashMap<String, usize>>,
}

impl WorkspaceInner {
    async fn git_dir(&self) -> Result<&PathBuf, WorkspaceError> {
        self.resolved_git_dir
            .get_or_try_init(|| self.git.resolve_git_dir(&self.repo_root))
            .await
    }

    async fn commit_seed_cache(&self) -> Result<&SeedCache, WorkspaceError> {
        self.commit_seed_cache
            .get_or_try_init(|| async {
                let dir = self.state_dir.join("checkout-seeds");
                let canon = ensure_private_dir(&dir).await?;
                Ok(SeedCache::with_locks_dir(canon, self.locks_dir.clone()))
            })
            .await
    }

    async fn build_seed_cache(&self) -> Result<&SeedCache, WorkspaceError> {
        self.build_seed_cache
            .get_or_try_init(|| async {
                if let Some(ref explicit) = self.explicit_build_cache {
                    return Ok(explicit.clone());
                }
                let dir = self.state_dir.join("cache-seeds");
                let canon = ensure_private_dir(&dir).await?;
                Ok(SeedCache::with_locks_dir(canon, self.locks_dir.clone()))
            })
            .await
    }

    fn lock_options(&self) -> LockOptions {
        LockOptions {
            timeout: None,
            cancel: self.cancel.clone(),
        }
    }

    fn cleanup_lock_options() -> LockOptions {
        LockOptions {
            timeout: Some(CLEANUP_LOCK_TIMEOUT),
            cancel: None,
        }
    }

    fn cleanup_git(&self) -> GitClient {
        self.git.without_cancellation()
    }

    fn repo_lock(&self, git_dir: &Path) -> AsyncFileLock {
        let key = canonical_path(git_dir).to_string_lossy().into_owned();
        AsyncFileLock::for_key(&self.locks_dir, "git-dir", &key)
    }

    fn commit_seed_lock(&self, commit_sha: &str) -> AsyncFileLock {
        AsyncFileLock::for_key(&self.locks_dir, "commit-seed", commit_sha)
    }

    fn register_active(&self, entry_name: &str) {
        let mut entries = self
            .active_entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *entries.entry(entry_name.to_owned()).or_insert(0) += 1;
    }

    fn unregister_active(&self, entry_name: &str) {
        let mut entries = self
            .active_entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = entries.get_mut(entry_name) {
            if *count <= 1 {
                entries.remove(entry_name);
            } else {
                *count -= 1;
            }
        }
    }

    fn active_count(&self) -> usize {
        self.active_entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .sum()
    }

    fn is_active(&self, entry_name: &str) -> bool {
        self.active_entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(entry_name)
    }

    async fn ensure_commit_seed(
        &self,
        git_dir: &Path,
        commit_sha: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let cache = self.commit_seed_cache().await?;
        let seed_path = cache.get_seed_path(COMMIT_SEED_NAMESPACE, commit_sha)?;
        let _guard = self
            .commit_seed_lock(commit_sha)
            .acquire_with_options(&self.lock_options())
            .await?;

        if cache.has_seed(COMMIT_SEED_NAMESPACE, commit_sha).await? {
            return Ok(seed_path);
        }

        let stage_parent = seed_path
            .parent()
            .ok_or_else(|| WorkspaceError::IoError("commit seed path has no parent".to_owned()))?
            .to_path_buf();
        let stage_parent_canon = ensure_private_dir(&stage_parent).await?;
        let stage_dir = stage_parent_canon.join(format!(".stage-{commit_sha}-{}", Uuid::new_v4()));
        let temp_index_file = stage_parent_canon.join(format!(".index-{}", Uuid::new_v4()));
        ensure_private_dir(&stage_dir).await?;

        let populate_res = async {
            self.git
                .checkout_tree_to_dir(git_dir, &stage_dir, &temp_index_file, commit_sha)
                .await?;
            let promoted = cache
                .promote_from(
                    COMMIT_SEED_NAMESPACE,
                    commit_sha,
                    &stage_dir,
                    &SeedPromoteOptions {
                        strip_paths: Vec::new(),
                        skip_sanitize: true,
                        clone_options: CloneOptions {
                            reflink_mode: ReflinkMode::Auto,
                            timeout: self.cow_timeout,
                            cancel: self.cancel.clone(),
                        },
                        lock_options: self.lock_options(),
                    },
                )
                .await?;
            if !promoted {
                // Empty commit tree (rare) or direct move fallback
                let stage_move = stage_dir.clone();
                let target_move = seed_path.clone();
                let _ =
                    tokio::task::spawn_blocking(move || fs::rename(stage_move, target_move)).await;
            }
            Ok::<PathBuf, WorkspaceError>(seed_path)
        }
        .await;

        // Always clean up temp index and stage dir so nothing leaks on success or failure.
        let idx_cleanup = temp_index_file.clone();
        let stage_cleanup = stage_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = fs::remove_file(&idx_cleanup);
            let _ = remove_tree_sync(&stage_cleanup);
        })
        .await;

        populate_res
    }

    async fn checkout_worktree(
        &self,
        git_dir: &Path,
        commit_ref: &str,
        checkout_path: &Path,
        kind: WorktreeAddKind<'_>,
    ) -> Result<(String, bool), WorkspaceError> {
        let commit_sha = self.git.rev_parse_commit(git_dir, commit_ref).await?;

        if self.strategy != CheckoutStrategy::GitWorktree {
            let mut cow_created_branch = false;
            let attempt = self
                .try_cow_seed_checkout(
                    git_dir,
                    &commit_sha,
                    checkout_path,
                    kind,
                    &mut cow_created_branch,
                )
                .await;
            match attempt {
                Ok(used_cow) => return Ok((commit_sha, used_cow)),
                Err(err) => {
                    let _ = self.remove_worktree_by_path(git_dir, checkout_path).await;
                    if cow_created_branch && let WorktreeAddKind::NewBranch(branch) = kind {
                        let _ = self.delete_branch_cleanup(git_dir, branch).await;
                    }
                    if self.strategy == CheckoutStrategy::CowSeed
                        || matches!(
                            err,
                            WorkspaceError::Cancelled(_)
                                | WorkspaceError::Timeout(_)
                                | WorkspaceError::InvalidRef(_)
                        )
                    {
                        return Err(err);
                    }
                    tracing::debug!(
                        error = %err,
                        checkout_path = %checkout_path.display(),
                        "CoW seed checkout failed; falling back to standard git worktree add"
                    );
                }
            }
        }

        let _repo_guard = self
            .repo_lock(git_dir)
            .acquire_with_options(&self.lock_options())
            .await?;
        self.add_worktree_locked(git_dir, checkout_path, &commit_sha, kind, false)
            .await?;
        Ok((commit_sha, false))
    }

    async fn try_cow_seed_checkout(
        &self,
        git_dir: &Path,
        commit_sha: &str,
        checkout_path: &Path,
        kind: WorktreeAddKind<'_>,
        created_branch: &mut bool,
    ) -> Result<bool, WorkspaceError> {
        let seed_path = self.ensure_commit_seed(git_dir, commit_sha).await?;

        {
            let _repo_guard = self
                .repo_lock(git_dir)
                .acquire_with_options(&self.lock_options())
                .await?;
            self.add_worktree_locked(git_dir, checkout_path, commit_sha, kind, true)
                .await?;
            if matches!(kind, WorktreeAddKind::NewBranch(_)) {
                *created_branch = true;
            }
        }

        let clone_opts = CloneOptions {
            reflink_mode: ReflinkMode::Always,
            timeout: self.cow_timeout,
            cancel: self.cancel.clone(),
        };

        match CowFs::clone_dir(&seed_path, checkout_path, &clone_opts).await {
            Ok(outcome) if outcome.used_cow => {
                self.git.reset_mixed(checkout_path, commit_sha).await?;
                Ok(true)
            }
            Ok(_) | Err(WorkspaceError::CowFailed(_)) => {
                if self.strategy == CheckoutStrategy::CowSeed {
                    return Err(WorkspaceError::CowFailed(format!(
                        "copy-on-write commit seed clone unavailable for {}",
                        checkout_path.display()
                    )));
                }
                // Copy-on-write unavailable on this filesystem -> populate via normal git checkout.
                self.git.checkout_force_head(checkout_path).await?;
                Ok(false)
            }
            Err(other) => Err(other),
        }
    }

    async fn add_worktree_locked(
        &self,
        git_dir: &Path,
        checkout_path: &Path,
        commit_sha: &str,
        kind: WorktreeAddKind<'_>,
        no_checkout: bool,
    ) -> Result<(), WorkspaceError> {
        match kind {
            WorktreeAddKind::Detach => {
                self.git
                    .worktree_add_detached(git_dir, checkout_path, commit_sha, no_checkout)
                    .await
            }
            WorktreeAddKind::NewBranch(branch) => {
                self.git
                    .worktree_add_new_branch(
                        git_dir,
                        checkout_path,
                        branch,
                        commit_sha,
                        no_checkout,
                    )
                    .await
            }
            WorktreeAddKind::ExistingBranch(branch) => {
                self.git
                    .worktree_add_existing_branch(git_dir, checkout_path, branch, no_checkout)
                    .await
            }
        }
    }

    async fn remove_worktree_by_path(
        &self,
        git_dir: &Path,
        checkout_path: &Path,
    ) -> Result<(), WorkspaceError> {
        let _repo_guard = self
            .repo_lock(git_dir)
            .acquire_with_options(&Self::cleanup_lock_options())
            .await?;

        let git = self.cleanup_git();
        if git
            .worktree_remove(git_dir, checkout_path, true)
            .await
            .is_err()
        {
            let target = checkout_path.to_path_buf();
            let _ = tokio::task::spawn_blocking(move || remove_tree_sync(&target)).await;
            let _ = git.worktree_prune(git_dir).await;
        }
        Ok(())
    }

    async fn delete_branch_cleanup(
        &self,
        git_dir: &Path,
        branch_name: &str,
    ) -> Result<(), WorkspaceError> {
        let _repo_guard = self
            .repo_lock(git_dir)
            .acquire_with_options(&Self::cleanup_lock_options())
            .await?;
        self.cleanup_git().delete_branch(git_dir, branch_name).await
    }

    async fn hydrate_seed_if_requested(
        &self,
        seed: Option<&SeedSpec>,
        cache_dir_path: &Path,
    ) -> Result<(Option<PathBuf>, BTreeMap<String, String>), WorkspaceError> {
        let mut env = BTreeMap::new();
        let Some(spec) = seed else {
            return Ok((None, env));
        };

        let cache_dir = ensure_private_dir(cache_dir_path).await?;
        let build_cache = self.build_seed_cache().await?;
        let apply_opts = SeedApplyOptions {
            strip_paths: spec.strip_paths.clone(),
            skip_validation: false,
            clone_options: CloneOptions {
                reflink_mode: ReflinkMode::Auto,
                timeout: self.cow_timeout,
                cancel: self.cancel.clone(),
            },
            lock_options: self.lock_options(),
        };

        match build_cache
            .seed_to(&spec.namespace, &spec.key, &cache_dir, &apply_opts)
            .await
        {
            Ok(_) => {}
            Err(err @ (WorkspaceError::SeedUnsafe(_) | WorkspaceError::Cancelled(_))) => {
                return Err(err);
            }
            Err(err) => {
                tracing::debug!(
                    error = %err,
                    namespace = %spec.namespace,
                    key = %spec.key,
                    "optional build seed hydration failed; continuing with empty cache dir"
                );
            }
        }

        if let Some(ref env_var) = spec.env_var {
            env.insert(env_var.clone(), cache_dir.to_string_lossy().into_owned());
        }
        Ok((Some(cache_dir), env))
    }
}

#[derive(Debug, Clone, Copy)]
enum WorktreeAddKind<'a> {
    Detach,
    NewBranch(&'a str),
    ExistingBranch(&'a str),
}

/// Unified Git workspace manager supporting detached, branch, and isolated-commit checkouts
/// with cross-process OS file locking and Copy-on-Write seed acceleration.
#[derive(Debug, Clone)]
pub struct GitWorkspace {
    inner: Arc<WorkspaceInner>,
}

impl GitWorkspace {
    /// Create a new [`GitWorkspace`] from `config`.
    pub fn new(config: GitWorkspaceConfig) -> Self {
        let state_dir = normalize_lexical(&config.state_dir);
        let run_id = config
            .run_id
            .unwrap_or_else(|| format!("run-{}", &Uuid::new_v4().to_string()[..8]));
        let worktrees_root = config.worktrees_root.map_or_else(
            || state_dir.join("worktrees").join(&run_id),
            |p| normalize_lexical(&p),
        );
        let locks_dir = state_dir.join("locks");

        let mut git = GitClient::new().with_timeout(config.git_timeout);
        if let Some(ref cancel) = config.cancel {
            git = git.with_cancellation(cancel.clone());
        }

        Self {
            inner: Arc::new(WorkspaceInner {
                repo_root: normalize_lexical(&config.repo_root),
                state_dir,
                locks_dir,
                run_id,
                worktrees_root,
                strategy: config.checkout_strategy,
                default_author: config.default_author,
                git,
                cow_timeout: config.cow_timeout,
                cancel: config.cancel,
                explicit_build_cache: config.build_seed_cache,
                resolved_git_dir: OnceCell::new(),
                commit_seed_cache: OnceCell::new(),
                build_seed_cache: OnceCell::new(),
                active_entries: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Borrow the configured source repository path.
    pub fn repo_root(&self) -> &Path {
        &self.inner.repo_root
    }

    /// Borrow the persistent state directory (locks + seeds).
    pub fn state_dir(&self) -> &Path {
        &self.inner.state_dir
    }

    /// Borrow the run worktrees root directory.
    pub fn worktrees_root(&self) -> &Path {
        &self.inner.worktrees_root
    }

    /// Borrow the run identifier.
    pub fn run_id(&self) -> &str {
        &self.inner.run_id
    }

    /// Return the configured checkout strategy.
    pub fn strategy(&self) -> CheckoutStrategy {
        self.inner.strategy
    }

    /// Borrow the underlying [`GitClient`].
    pub fn git(&self) -> &GitClient {
        &self.inner.git
    }

    /// Return a handle to the build-cache [`SeedCache`] under `state_dir/cache-seeds`
    /// (or the explicitly configured build seed cache).
    pub async fn build_seed_cache(&self) -> Result<&SeedCache, WorkspaceError> {
        self.inner.build_seed_cache().await
    }

    /// Provision a workspace according to `mode` and return an RAII [`WorkspaceLease`].
    #[tracing::instrument(
        name = "workspace.checkout",
        skip(self),
        fields(run_id = %self.inner.run_id, strategy = ?self.inner.strategy)
    )]
    pub async fn checkout(&self, mode: CheckoutMode) -> Result<WorkspaceLease, WorkspaceError> {
        match mode {
            CheckoutMode::Detached {
                commit,
                lease_id,
                seed,
            } => self.checkout_detached(commit, lease_id, seed).await,
            CheckoutMode::Branch {
                name,
                base_ref,
                resume,
                worktree_path,
                seed,
            } => {
                self.checkout_branch(name, base_ref, resume, worktree_path, seed)
                    .await
            }
            CheckoutMode::IsolatedCommit { commit, seed } => {
                self.checkout_isolated(commit, seed).await
            }
        }
    }

    /// Convenience helper that checks out an isolated single-commit workspace, runs `f`,
    /// automatically validates `.git` integrity (`WORKSPACE_TAMPER_DETECTED` on tampering),
    /// and always releases the isolated checkout afterward.
    pub async fn with_isolated_commit<F, Fut, T>(
        &self,
        commit: impl Into<String>,
        seed: Option<SeedSpec>,
        f: F,
    ) -> Result<T, WorkspaceError>
    where
        F: FnOnce(&WorkspaceLease) -> Fut,
        Fut: Future<Output = Result<T, WorkspaceError>>,
    {
        let lease = self
            .checkout(CheckoutMode::IsolatedCommit {
                commit: commit.into(),
                seed,
            })
            .await?;

        let callback_res = f(&lease).await;
        let validation_res = if callback_res.is_ok() {
            lease.validate().await
        } else {
            Ok(())
        };
        let _ = lease.release().await;

        let value = callback_res?;
        validation_res?;
        Ok(value)
    }

    /// Remove a worktree directory cleanly via `git worktree remove --force` under OS lock.
    pub async fn remove_worktree(&self, worktree_path: &Path) -> Result<(), WorkspaceError> {
        let git_dir = self.inner.git_dir().await?;
        let target = normalize_lexical(worktree_path);
        self.inner.remove_worktree_by_path(git_dir, &target).await
    }

    /// Prune orphaned directories under `worktrees_root` left behind by crashed runs,
    /// then run `git worktree prune` under the repository OS lock.
    ///
    /// Always preserves currently active leases and (by default) resumable `branch-*` directories.
    #[tracing::instrument(
        name = "workspace.prune_orphans",
        skip(self, opts),
        fields(
            worktrees_root = %self.inner.worktrees_root.display(),
            include_branches = opts.include_branches
        )
    )]
    pub async fn prune_orphans(
        &self,
        opts: &PruneOrphansOptions,
    ) -> Result<Vec<PathBuf>, WorkspaceError> {
        let root = self.inner.worktrees_root.clone();
        let include_branches = opts.include_branches;
        let max_age = opts.max_age;

        // Serialize orphan sweeps against concurrent git worktree operations if repo is valid.
        let repo_guard = if let Ok(git_dir) = self.inner.git_dir().await {
            Some(
                self.inner
                    .repo_lock(git_dir)
                    .acquire_with_options(&self.inner.lock_options())
                    .await?,
            )
        } else {
            None
        };

        let inner = Arc::clone(&self.inner);
        let removed = tokio::task::spawn_blocking(move || -> Vec<PathBuf> {
            let Ok(entries) = fs::read_dir(&root) else {
                return Vec::new();
            };
            let now = SystemTime::now();
            let mut pruned = Vec::new();

            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if inner.is_active(&name) {
                    continue;
                }
                if !include_branches
                    && (name.starts_with("branch-") || name.starts_with("cache-branch-"))
                {
                    continue;
                }
                let entry_path = entry.path();
                if let Some(min_age) = max_age
                    && let Ok(meta) = fs::symlink_metadata(&entry_path)
                    && let Ok(modified) = meta.modified()
                    && now.duration_since(modified).unwrap_or(Duration::ZERO) < min_age
                {
                    continue;
                }
                let _ = remove_tree_sync(&entry_path);
                pruned.push(entry_path);
            }
            pruned
        })
        .await
        .map_err(|err| WorkspaceError::IoError(format!("prune_orphans task failed: {err}")))?;

        if !removed.is_empty() {
            if let Ok(git_dir) = self.inner.git_dir().await {
                let _ = self.inner.git.worktree_prune(git_dir).await;
            }
            let wt_root = self.inner.worktrees_root.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = fs::remove_dir(&wt_root);
                if let Some(parent) = wt_root.parent() {
                    let _ = fs::remove_dir(parent);
                }
            })
            .await;
        }

        drop(repo_guard);
        Ok(removed)
    }

    /// Clean up run worktree directories (when no leases are active) and optionally
    /// remove persistent seed caches and lockfiles under `state_dir`.
    pub async fn dispose(&self, opts: &DisposeOptions) -> Result<(), WorkspaceError> {
        if self.inner.active_count() > 0 {
            return Ok(());
        }
        let wt_root = self.inner.worktrees_root.clone();
        let state_dir = self.inner.state_dir.clone();
        let remove_seeds = opts.remove_seeds;

        tokio::task::spawn_blocking(move || {
            let _ = remove_tree_sync(&wt_root);
            if let Some(parent) = wt_root.parent() {
                let _ = fs::remove_dir(parent);
            }
            if remove_seeds {
                let _ = remove_tree_sync(&state_dir.join("checkout-seeds"));
                let _ = remove_tree_sync(&state_dir.join("cache-seeds"));
                let _ = remove_tree_sync(&state_dir.join("locks"));
            }
            let _ = fs::remove_dir(&state_dir);
        })
        .await
        .map_err(|err| WorkspaceError::IoError(format!("dispose task failed: {err}")))?;

        Ok(())
    }

    async fn checkout_detached(
        &self,
        commit: String,
        lease_id: Option<String>,
        seed: Option<SeedSpec>,
    ) -> Result<WorkspaceLease, WorkspaceError> {
        validate_commit_ref(&commit)?;
        let lease_id = lease_id.unwrap_or_else(|| {
            format!(
                "lease-{}",
                &Uuid::new_v4().to_string().replace('-', "")[..12]
            )
        });
        validate_lease_id(&lease_id)?;

        let git_dir = self.inner.git_dir().await?.clone();
        let wt_root = ensure_private_dir(&self.inner.worktrees_root).await?;
        let lease_root = ensure_private_dir(&wt_root.join(&lease_id)).await?;
        let checkout_path = lease_root.join(format!("wt-{lease_id}"));

        self.inner.register_active(&lease_id);
        let mut created_worktree = false;
        let setup_res = async {
            let (commit_sha, used_cow) = self
                .inner
                .checkout_worktree(&git_dir, &commit, &checkout_path, WorktreeAddKind::Detach)
                .await?;
            created_worktree = true;

            let expected_git_pointer = read_git_pointer(&checkout_path).await?;
            let (cache_dir, env) = self
                .inner
                .hydrate_seed_if_requested(seed.as_ref(), &lease_root.join("cache"))
                .await?;

            Ok::<WorkspaceLease, WorkspaceError>(WorkspaceLease {
                inner: Arc::clone(&self.inner),
                lease_id: lease_id.clone(),
                active_entry_names: vec![lease_id.clone()],
                mode: CheckoutMode::Detached {
                    commit,
                    lease_id: Some(lease_id.clone()),
                    seed,
                },
                path: canonical_path(&checkout_path),
                lease_root: lease_root.clone(),
                base_commit: commit_sha,
                used_cow_checkout: used_cow,
                cache_dir,
                env,
                expected_git_pointer,
                private_git_dir: None,
                source_git_dir: Some(git_dir.clone()),
                released: false,
            })
        }
        .await;

        if setup_res.is_err() {
            if created_worktree {
                let _ = self
                    .inner
                    .remove_worktree_by_path(&git_dir, &checkout_path)
                    .await;
            }
            self.inner.unregister_active(&lease_id);
            let cleanup = lease_root.clone();
            let _ = tokio::task::spawn_blocking(move || remove_tree_sync(&cleanup)).await;
        }
        setup_res
    }

    #[allow(clippy::too_many_lines)]
    async fn checkout_branch(
        &self,
        name: String,
        base_ref: Option<String>,
        resume: bool,
        worktree_path: Option<PathBuf>,
        seed: Option<SeedSpec>,
    ) -> Result<WorkspaceLease, WorkspaceError> {
        validate_branch_name(&name)?;
        let base_ref_owned = base_ref.clone().unwrap_or_else(|| "HEAD".to_owned());
        validate_commit_ref(&base_ref_owned)?;

        let git_dir = self.inner.git_dir().await?.clone();
        let sanitized_dir_name = format!("branch-{}", sanitize_branch_dir_name(&name));
        let cache_entry_name = format!("cache-{sanitized_dir_name}");
        let target_path = if let Some(custom) = worktree_path {
            normalize_lexical(&custom)
        } else {
            self.inner.worktrees_root.join(&sanitized_dir_name)
        };

        let mut active_entry_names = Vec::with_capacity(2);
        if let Some(entry_name) = tokio::task::spawn_blocking({
            let wt_root = self.inner.worktrees_root.clone();
            let target = target_path.clone();
            move || first_entry_under_root(&wt_root, &target)
        })
        .await
        .map_err(|err| {
            WorkspaceError::IoError(format!("resolve worktree path task failed: {err}"))
        })? {
            active_entry_names.push(entry_name);
        }
        if !active_entry_names.contains(&cache_entry_name) {
            active_entry_names.push(cache_entry_name.clone());
        }

        for entry in &active_entry_names {
            self.inner.register_active(entry);
        }

        let cache_target = self.inner.worktrees_root.join(&cache_entry_name);
        let cache_existed_before = tokio::task::spawn_blocking({
            let p = cache_target.clone();
            move || fs::symlink_metadata(&p).is_ok()
        })
        .await
        .unwrap_or(false);

        let mut created_worktree = false;
        let mut created_branch = false;
        let setup_res = async {
            if let Some(parent) = target_path.parent() {
                ensure_private_dir(parent).await?;
            }
            let branch_exists = self.inner.git.branch_exists(&git_dir, &name).await?;
            let dir_exists = tokio::task::spawn_blocking({
                let p = target_path.clone();
                move || fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir())
            })
            .await
            .map_err(|err| WorkspaceError::IoError(format!("branch dir check failed: {err}")))?;

            let (commit_sha, used_cow) = if resume && dir_exists && branch_exists {
                let sha = self.inner.git.current_head(&target_path).await?;
                (sha, false)
            } else {
                if dir_exists {
                    self.inner
                        .remove_worktree_by_path(&git_dir, &target_path)
                        .await?;
                }
                let (kind, checkout_ref) = if branch_exists {
                    (
                        WorktreeAddKind::ExistingBranch(&name),
                        format!("refs/heads/{name}"),
                    )
                } else {
                    (WorktreeAddKind::NewBranch(&name), base_ref_owned)
                };
                let outcome = self
                    .inner
                    .checkout_worktree(&git_dir, &checkout_ref, &target_path, kind)
                    .await?;
                created_worktree = true;
                created_branch = !branch_exists;
                outcome
            };

            let canon_wt = canonical_path(&target_path);
            let expected_git_pointer = read_git_pointer(&canon_wt).await?;
            let (cache_dir, env) = self
                .inner
                .hydrate_seed_if_requested(seed.as_ref(), &cache_target)
                .await?;

            Ok::<WorkspaceLease, WorkspaceError>(WorkspaceLease {
                inner: Arc::clone(&self.inner),
                lease_id: sanitized_dir_name,
                active_entry_names: active_entry_names.clone(),
                mode: CheckoutMode::Branch {
                    name: name.clone(),
                    base_ref,
                    resume,
                    worktree_path: Some(canon_wt.clone()),
                    seed,
                },
                path: canon_wt.clone(),
                lease_root: canon_wt,
                base_commit: commit_sha,
                used_cow_checkout: used_cow,
                cache_dir,
                env,
                expected_git_pointer,
                private_git_dir: None,
                source_git_dir: Some(git_dir.clone()),
                released: false,
            })
        }
        .await;

        if setup_res.is_err() {
            if created_worktree {
                let _ = self
                    .inner
                    .remove_worktree_by_path(&git_dir, &target_path)
                    .await;
            }
            if created_branch {
                let _ = self.inner.delete_branch_cleanup(&git_dir, &name).await;
            }
            if !cache_existed_before {
                let cache_cleanup = cache_target.clone();
                let _ = tokio::task::spawn_blocking(move || remove_tree_sync(&cache_cleanup)).await;
            }
            for entry in &active_entry_names {
                self.inner.unregister_active(entry);
            }
        }
        setup_res
    }

    async fn checkout_isolated(
        &self,
        commit: String,
        seed: Option<SeedSpec>,
    ) -> Result<WorkspaceLease, WorkspaceError> {
        validate_commit_ref(&commit)?;
        let source_git_dir = self.inner.git_dir().await?.clone();
        let commit_sha = self
            .inner
            .git
            .rev_parse_commit(&source_git_dir, &commit)
            .await?;

        let wt_root = ensure_private_dir(&self.inner.worktrees_root).await?;
        let dir_name = format!(
            "private-{}",
            &Uuid::new_v4().to_string().replace('-', "")[..12]
        );
        let sandbox_root = ensure_private_dir(&wt_root.join(&dir_name)).await?;

        self.inner.register_active(&dir_name);
        let setup_res = async {
            let private_git_dir = self
                .inner
                .git
                .init_isolated_commit(&source_git_dir, &sandbox_root, &commit_sha)
                .await?;

            let checkout_path = sandbox_root.join("checkout");
            let (_, used_cow) = self
                .inner
                .checkout_worktree(
                    &private_git_dir,
                    &commit_sha,
                    &checkout_path,
                    WorktreeAddKind::Detach,
                )
                .await?;

            let expected_git_pointer = read_git_pointer(&checkout_path).await?;
            let (cache_dir, env) = self
                .inner
                .hydrate_seed_if_requested(seed.as_ref(), &sandbox_root.join("cache"))
                .await?;

            Ok::<WorkspaceLease, WorkspaceError>(WorkspaceLease {
                inner: Arc::clone(&self.inner),
                lease_id: dir_name.clone(),
                active_entry_names: vec![dir_name.clone()],
                mode: CheckoutMode::IsolatedCommit { commit, seed },
                path: canonical_path(&checkout_path),
                lease_root: sandbox_root.clone(),
                base_commit: commit_sha,
                used_cow_checkout: used_cow,
                cache_dir,
                env,
                expected_git_pointer,
                private_git_dir: Some(private_git_dir),
                source_git_dir: None,
                released: false,
            })
        }
        .await;

        if setup_res.is_err() {
            self.inner.unregister_active(&dir_name);
            let cleanup = sandbox_root.clone();
            let _ = tokio::task::spawn_blocking(move || remove_tree_sync(&cleanup)).await;
        }
        setup_res
    }
}

/// RAII handle owning a checked-out Git worktree or isolated single-commit repository.
///
/// Call [`WorkspaceLease::release`] for clean async teardown (or [`WorkspaceLease::persist`]
/// to retain a resumable branch worktree on disk). Dropping an unreleased lease logs a
/// warning and performs best-effort cleanup so workspaces never leak silently.
#[derive(Debug)]
pub struct WorkspaceLease {
    inner: Arc<WorkspaceInner>,
    lease_id: String,
    active_entry_names: Vec<String>,
    mode: CheckoutMode,
    path: PathBuf,
    lease_root: PathBuf,
    base_commit: String,
    used_cow_checkout: bool,
    cache_dir: Option<PathBuf>,
    env: BTreeMap<String, String>,
    expected_git_pointer: String,
    private_git_dir: Option<PathBuf>,
    source_git_dir: Option<PathBuf>,
    released: bool,
}

impl WorkspaceLease {
    /// Unique identifier for this lease.
    pub fn lease_id(&self) -> &str {
        &self.lease_id
    }

    /// Checkout mode used to provision this lease.
    pub const fn mode(&self) -> &CheckoutMode {
        &self.mode
    }

    /// Working tree directory path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Enclosing lease root directory (contains `path` and optional `cache/`).
    pub fn lease_root(&self) -> &Path {
        &self.lease_root
    }

    /// Resolved commit SHA that this checkout started from.
    pub fn base_commit(&self) -> &str {
        &self.base_commit
    }

    /// Whether copy-on-write commit-seed acceleration was used to populate this checkout.
    pub const fn used_cow_checkout(&self) -> bool {
        self.used_cow_checkout
    }

    /// Optional hydrated build-cache directory associated with this lease.
    pub fn cache_dir(&self) -> Option<&Path> {
        self.cache_dir.as_deref()
    }

    /// Environment variables exported for this lease (e.g., build-cache env var).
    pub const fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    /// Returns `true` if [`Self::release`] or [`Self::persist`] has already been called.
    pub const fn is_released(&self) -> bool {
        self.released
    }

    /// Verify `.git` pointer integrity (and isolated repo boundaries for `IsolatedCommit`),
    /// returning [`WorkspaceError::TamperDetected`] (`WORKSPACE_TAMPER_DETECTED`) if modified,
    /// replaced with a symlink/directory, or removed.
    #[tracing::instrument(
        name = "workspace.lease.validate",
        level = "debug",
        skip(self),
        fields(lease_id = %self.lease_id, path = %self.path.display())
    )]
    pub async fn validate(&self) -> Result<(), WorkspaceError> {
        let dot_git = self.path.join(".git");
        let expected_pointer = self.expected_git_pointer.clone();
        let private_git_dir = self.private_git_dir.clone();
        let expected_shallow = format!("{}\n", self.base_commit);

        tokio::task::spawn_blocking(move || -> Result<(), WorkspaceError> {
            let meta = fs::symlink_metadata(&dot_git).map_err(|err| {
                WorkspaceError::TamperDetected(format!(
                    "worktree .git pointer {} was removed or unreadable: {err}",
                    dot_git.display()
                ))
            })?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(WorkspaceError::TamperDetected(format!(
                    "worktree .git pointer {} was replaced with a non-file entry",
                    dot_git.display()
                )));
            }
            let actual = fs::read_to_string(&dot_git).map_err(|err| {
                WorkspaceError::TamperDetected(format!(
                    "worktree .git pointer {} could not be read: {err}",
                    dot_git.display()
                ))
            })?;
            if actual != expected_pointer {
                return Err(WorkspaceError::TamperDetected(format!(
                    "worktree .git pointer {} was modified",
                    dot_git.display()
                )));
            }

            if let Some(ref priv_git) = private_git_dir {
                if fs::symlink_metadata(priv_git.join("objects/info/alternates")).is_ok() {
                    return Err(WorkspaceError::TamperDetected(
                        "isolated repository unexpectedly contains objects/info/alternates"
                            .to_owned(),
                    ));
                }
                let shallow_path = priv_git.join("shallow");
                let shallow_meta = fs::symlink_metadata(&shallow_path).map_err(|err| {
                    WorkspaceError::TamperDetected(format!(
                        "isolated repository shallow boundary missing or unreadable: {err}"
                    ))
                })?;
                if shallow_meta.file_type().is_symlink() || !shallow_meta.is_file() {
                    return Err(WorkspaceError::TamperDetected(
                        "isolated repository shallow boundary was replaced with a non-file entry"
                            .to_owned(),
                    ));
                }
                let shallow = fs::read_to_string(&shallow_path).map_err(|err| {
                    WorkspaceError::TamperDetected(format!(
                        "isolated repository shallow boundary missing or unreadable: {err}"
                    ))
                })?;
                if shallow != expected_shallow {
                    return Err(WorkspaceError::TamperDetected(
                        "isolated repository shallow boundary was modified".to_owned(),
                    ));
                }
            }
            Ok(())
        })
        .await
        .map_err(|err| WorkspaceError::IoError(format!("validate task failed: {err}")))?
    }

    /// Stage all changes in this workspace (unstage optional `exclude_paths`), validate
    /// `.git` integrity, and commit them if the working tree has staged changes.
    ///
    /// Returns `Ok(None)` when the index has no staged changes to commit (including
    /// when all dirty files were excluded via `exclude_paths`), or `Ok(Some(commit_sha))`
    /// after creating a new commit.
    #[tracing::instrument(
        name = "workspace.lease.commit_changes",
        skip(self, author, exclude_paths),
        fields(lease_id = %self.lease_id, path = %self.path.display())
    )]
    pub async fn commit_changes(
        &self,
        message: &str,
        author: Option<&CommitAuthor>,
        exclude_paths: &[&str],
    ) -> Result<Option<String>, WorkspaceError> {
        self.validate().await?;

        self.inner.git.add_all(&self.path).await?;
        for rel in exclude_paths {
            let _ = self.inner.git.reset_head_path(&self.path, rel).await;
        }

        if !self.inner.git.has_staged_changes(&self.path).await? {
            return Ok(None);
        }

        let effective_author = author.unwrap_or(&self.inner.default_author);
        let sha = self
            .inner
            .git
            .commit(&self.path, message, effective_author)
            .await?;
        Ok(Some(sha))
    }

    fn unregister_active_entries(&self) {
        for entry in &self.active_entry_names {
            self.inner.unregister_active(entry);
        }
    }

    /// Retain this worktree on disk (e.g., a resumable branch session) and disarm RAII cleanup.
    ///
    /// Returns the working tree path.
    pub fn persist(mut self) -> PathBuf {
        self.released = true;
        self.unregister_active_entries();
        self.path.clone()
    }

    /// Explicitly tear down this workspace lease asynchronously, removing the worktree and
    /// pruning Git administrative metadata under the repository OS lock.
    #[tracing::instrument(
        name = "workspace.lease.release",
        level = "debug",
        skip(self),
        fields(lease_id = %self.lease_id, path = %self.path.display())
    )]
    pub async fn release(mut self) -> Result<(), WorkspaceError> {
        if self.released {
            return Ok(());
        }
        self.released = true;
        self.unregister_active_entries();

        let worktree_remove_res = if let Some(ref git_dir) = self.source_git_dir {
            self.inner
                .remove_worktree_by_path(git_dir, &self.path)
                .await
        } else {
            Ok(())
        };

        let cleanup_root = self.lease_root.clone();
        let extra_cache = self
            .cache_dir
            .as_ref()
            .filter(|dir| !dir.starts_with(&cleanup_root))
            .cloned();
        let fs_cleanup_res = tokio::task::spawn_blocking(move || {
            let cache_res = extra_cache.map(|cache| remove_tree_sync(&cache));
            let root_res = remove_tree_sync(&cleanup_root);
            match (root_res, cache_res) {
                (Err(err), _) | (Ok(()), Some(Err(err))) => Err(err),
                (Ok(()), _) => Ok(()),
            }
        })
        .await
        .map_err(|err| WorkspaceError::IoError(format!("release cleanup task failed: {err}")))
        .and_then(|res| {
            res.map_err(|err| WorkspaceError::io("failed to remove lease directory", &err))
        });

        if let Err(ref err) = worktree_remove_res {
            tracing::warn!(
                lease_id = %self.lease_id,
                path = %self.path.display(),
                error = %err,
                "git worktree removal failed during release; filesystem cleanup still executed"
            );
        }

        fs_cleanup_res?;
        worktree_remove_res?;
        Ok(())
    }
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.unregister_active_entries();

        tracing::warn!(
            lease_id = %self.lease_id,
            path = %self.path.display(),
            "WorkspaceLease dropped without calling release().await or persist(); performing best-effort cleanup"
        );

        let _ = remove_tree_sync(&self.lease_root);
        if let Some(ref cache) = self.cache_dir
            && !cache.starts_with(&self.lease_root)
        {
            let _ = remove_tree_sync(cache);
        }

        if let Some(git_dir) = self.source_git_dir.clone()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let inner = Arc::clone(&self.inner);
            handle.spawn(async move {
                if let Ok(_guard) = inner
                    .repo_lock(&git_dir)
                    .acquire_with_options(&WorkspaceInner::cleanup_lock_options())
                    .await
                {
                    let _ = inner.cleanup_git().worktree_prune(&git_dir).await;
                }
            });
        }
    }
}

fn validate_lease_id(lease_id: &str) -> Result<(), WorkspaceError> {
    if lease_id.is_empty()
        || lease_id == "."
        || lease_id == ".."
        || lease_id.contains("..")
        || !lease_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(WorkspaceError::InvalidRef(format!(
            "invalid worktree lease_id: {lease_id:?}"
        )));
    }
    Ok(())
}

fn sanitize_branch_dir_name(branch: &str) -> String {
    let mut out = String::with_capacity(branch.len());
    let mut last_underscore = false;
    for ch in branch.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
    }
    if out.is_empty() {
        "branch".to_owned()
    } else {
        out
    }
}

fn first_entry_under_root(root: &Path, target: &Path) -> Option<String> {
    let canon_root = canonicalize_deepest_ancestor(root);
    let canon_target = canonicalize_deepest_ancestor(target);
    let root_components: Vec<Component<'_>> = canon_root.components().collect();
    let target_components: Vec<Component<'_>> = canon_target.components().collect();
    if target_components.len() <= root_components.len() {
        return None;
    }
    let prefix_matches = root_components
        .iter()
        .zip(target_components.iter())
        .all(|(r, t)| {
            #[cfg(any(target_os = "macos", windows))]
            {
                r.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&t.as_os_str().to_string_lossy())
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            {
                r == t
            }
        });
    if !prefix_matches {
        return None;
    }
    target_components[root_components.len()..]
        .iter()
        .find_map(|comp| match comp {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
}

async fn ensure_private_dir(dir: &Path) -> Result<PathBuf, WorkspaceError> {
    let target = normalize_lexical(dir);
    tokio::task::spawn_blocking(move || -> Result<PathBuf, WorkspaceError> {
        let existed = fs::symlink_metadata(&target).is_ok();
        fs::create_dir_all(&target).map_err(|err| {
            WorkspaceError::io(
                format!("failed to create directory {}", target.display()),
                &err,
            )
        })?;
        #[cfg(unix)]
        if !existed {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o700));
        }
        #[cfg(not(unix))]
        let _ = existed;
        Ok(canonical_path(&target))
    })
    .await
    .map_err(|err| WorkspaceError::IoError(format!("create dir task failed: {err}")))?
}

async fn read_git_pointer(checkout_path: &Path) -> Result<String, WorkspaceError> {
    let dot_git = checkout_path.join(".git");
    tokio::task::spawn_blocking(move || {
        fs::read_to_string(&dot_git).map_err(|err| {
            WorkspaceError::io(
                format!("failed to read worktree .git pointer {}", dot_git.display()),
                &err,
            )
        })
    })
    .await
    .map_err(|err| WorkspaceError::IoError(format!("read .git pointer task failed: {err}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn release_cleans_lease_root_and_extra_cache_even_when_worktree_remove_fails() {
        let root = canonical_path(
            &std::env::temp_dir().join(format!("cadre-ws-release-err-{}", Uuid::new_v4())),
        );
        let repo_dir = root.join("repo");
        let state_dir = root.join("state");
        fs::create_dir_all(&repo_dir).unwrap();

        let git = GitClient::new();
        git.run_in_cwd(&repo_dir, &["init", "-b", "main"], &BTreeMap::new())
            .await
            .unwrap();
        fs::write(repo_dir.join("README.md"), b"hello\n").unwrap();
        git.add_all(&repo_dir).await.unwrap();
        let head = git
            .commit(&repo_dir, "init", &CommitAuthor::default())
            .await
            .unwrap();

        let workspace = GitWorkspace::new(
            GitWorkspaceConfig::new(&repo_dir, &state_dir)
                .with_run_id("release-err-run")
                .with_checkout_strategy(CheckoutStrategy::GitWorktree),
        );

        // Prepare a build seed so the branch lease also owns an extra sibling cache directory.
        let seed_src = root.join("seed-src");
        fs::create_dir_all(&seed_src).unwrap();
        fs::write(seed_src.join("cached.bin"), b"123").unwrap();
        workspace
            .build_seed_cache()
            .await
            .unwrap()
            .promote_from("cargo", "k", &seed_src, &SeedPromoteOptions::default())
            .await
            .unwrap();

        let lease = workspace
            .checkout(CheckoutMode::Branch {
                name: "feat/release-err".to_owned(),
                base_ref: Some(head),
                resume: false,
                worktree_path: None,
                seed: Some(SeedSpec {
                    namespace: "cargo".to_owned(),
                    key: "k".to_owned(),
                    env_var: None,
                    strip_paths: Vec::new(),
                }),
            })
            .await
            .unwrap();
        let lease_root = lease.lease_root().to_path_buf();
        let extra_cache = lease.cache_dir().unwrap().to_path_buf();
        assert!(lease_root.is_dir());
        assert!(extra_cache.is_dir());

        // Replace `state_dir/locks` with a regular file so `repo_lock` inside
        // `remove_worktree_by_path` returns `WorkspaceError::LockFailed`.
        let locks_dir = state_dir.join("locks");
        remove_tree_sync(&locks_dir).unwrap();
        fs::write(&locks_dir, b"not-a-directory").unwrap();

        let err = lease.release().await.unwrap_err();
        assert_eq!(err.code(), "WORKSPACE_LOCK_FAILED");
        assert!(
            !lease_root.exists(),
            "lease_root must still be cleaned up when git worktree removal fails"
        );
        assert!(
            !extra_cache.exists(),
            "extra_cache must still be cleaned up when git worktree removal fails"
        );

        let _ = remove_tree_sync(&root);
    }
}
