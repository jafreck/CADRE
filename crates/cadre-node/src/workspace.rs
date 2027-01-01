//! N-API v3 bindings for `cadre-workspace`.
//!
//! Exposes `NativeCowFs`, `NativeSeedCache`, `NativeGitWorkspace`, and
//! `NativeWorkspaceLease` with structured `.code` preservation and cooperative
//! cancellation via `NativeCancelToken`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cadre_sandbox::TimeoutPolicy;
use cadre_workspace::{
    CacheKeyInput, CheckoutMode, CheckoutStrategy, CloneOptions, CloneOutcome, CommitAuthor, CowFs,
    DEFAULT_CLONE_TIMEOUT, DisposeOptions, GitWorkspace, GitWorkspaceConfig, LockOptions,
    PruneOrphansOptions, ReflinkMode, SeedApplyOptions, SeedCache, SeedPromoteOptions, SeedSpec,
    WorkspaceError, WorkspaceLease, compute_cache_seed_key, has_disallowed_seed_entries,
    hash_lockfiles, make_tree_removable, sanitize_cloned_seed_tree,
};
use napi_derive::napi;
use tokio::sync::Mutex as AsyncMutex;

use crate::cancel::NativeCancelToken;
use crate::error::encode_workspace_error;
use crate::sandbox::NativeTimeoutPolicy;

// ============================================================================
// Data transfer objects
// ============================================================================

/// Options controlling `NativeCowFs.cloneDir` and `NativeCowFs.cloneFile`.
#[napi(object)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativeCloneOptions {
    /// `"auto"` (default) or `"always"`.
    pub reflink_mode: Option<String>,
    /// Maximum wall-clock duration in milliseconds (`0` or omitted uses default 30s;
    /// pass `null`/unset with `noTimeout: true` for unlimited).
    pub timeout_ms: Option<f64>,
    /// When true, disables the default clone timeout.
    pub no_timeout: Option<bool>,
}

/// Result returned by `NativeCowFs.cloneDir` and `NativeCowFs.cloneFile`.
#[napi(object)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeCloneOutcome {
    pub used_cow: bool,
}

/// Inputs hashed deterministically to compute a content-addressed seed cache key.
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCacheKeyInput {
    pub toolchain_version: String,
    pub lockfile_hashes: HashMap<String, String>,
    pub build_profile: String,
}

/// Options controlling `NativeSeedCache.promoteSeed`.
#[napi(object)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativeSeedPromoteOptions {
    pub strip_paths: Option<Vec<String>>,
    pub skip_sanitize: Option<bool>,
    pub clone_options: Option<NativeCloneOptions>,
    pub lock_timeout_ms: Option<f64>,
}

/// Options controlling `NativeSeedCache.applySeed`.
#[napi(object)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativeSeedApplyOptions {
    pub strip_paths: Option<Vec<String>>,
    pub skip_validation: Option<bool>,
    pub clone_options: Option<NativeCloneOptions>,
    pub lock_timeout_ms: Option<f64>,
}

/// Git commit author identity.
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCommitAuthor {
    pub name: String,
    pub email: String,
}

/// Optional build-cache seed hydrated alongside a workspace checkout.
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSeedSpec {
    pub namespace: String,
    pub key: String,
    pub env_var: Option<String>,
    pub strip_paths: Option<Vec<String>>,
}

/// Unified checkout mode accepted by `NativeGitWorkspace.checkout`.
#[napi(object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeCheckoutMode {
    /// One of `"detached"`, `"branch"`, or `"isolatedCommit"`.
    pub mode: String,
    /// Commit ref for `"detached"` or `"isolatedCommit"`.
    pub commit: Option<String>,
    /// Optional explicit lease ID for `"detached"`.
    pub lease_id: Option<String>,
    /// Target branch name for `"branch"`.
    pub name: Option<String>,
    /// Starting ref when creating a new branch (defaults to `"HEAD"`).
    pub base_ref: Option<String>,
    /// Reuse existing worktree and branch when both exist (for `"branch"`).
    pub resume: Option<bool>,
    /// Optional explicit worktree directory path (for `"branch"`).
    pub worktree_path: Option<String>,
    /// Optional build-cache seed spec.
    pub seed: Option<NativeSeedSpec>,
}

/// Configuration for `NativeGitWorkspace`.
#[napi(object)]
#[derive(Debug, Clone, PartialEq)]
pub struct NativeGitWorkspaceConfig {
    pub repo_root: String,
    pub state_dir: String,
    pub worktrees_root: Option<String>,
    pub run_id: Option<String>,
    /// `"auto"` (default), `"cow-seed"`, or `"git-worktree"`.
    pub checkout_strategy: Option<String>,
    pub build_seed_cache_root: Option<String>,
    pub default_author: Option<NativeCommitAuthor>,
    pub git_timeout: Option<NativeTimeoutPolicy>,
    pub cow_timeout_ms: Option<f64>,
}

/// Options controlling `NativeGitWorkspace.pruneOrphans`.
#[napi(object)]
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativePruneOrphansOptions {
    pub include_branches: Option<bool>,
    pub max_age_ms: Option<f64>,
}

/// Options controlling `NativeGitWorkspace.dispose`.
#[napi(object)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeDisposeOptions {
    pub remove_seeds: Option<bool>,
}

// ============================================================================
// Conversion helpers
// ============================================================================

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn parse_non_negative_u64(val: f64, field: &str) -> Result<u64, WorkspaceError> {
    if !val.is_finite() || val < 0.0 || val > 9_007_199_254_740_991.0 {
        return Err(WorkspaceError::InvalidRef(format!(
            "invalid {field}: expected finite non-negative integer, got {val}"
        )));
    }
    Ok(val.trunc() as u64)
}

fn parse_optional_duration(
    val: Option<f64>,
    field: &str,
) -> Result<Option<Duration>, WorkspaceError> {
    match val {
        None => Ok(None),
        Some(v) => {
            let ms = parse_non_negative_u64(v, field)?;
            Ok((ms > 0).then(|| Duration::from_millis(ms)))
        }
    }
}

fn convert_reflink_mode(mode: Option<&str>) -> Result<ReflinkMode, WorkspaceError> {
    match mode {
        None | Some("auto") => Ok(ReflinkMode::Auto),
        Some("always") => Ok(ReflinkMode::Always),
        Some(other) => Err(WorkspaceError::CowFailed(format!(
            "unknown ReflinkMode: {other:?} (expected \"auto\" or \"always\")"
        ))),
    }
}

fn convert_clone_options(
    opts: Option<&NativeCloneOptions>,
    cancel_token: Option<&NativeCancelToken>,
) -> Result<CloneOptions, WorkspaceError> {
    let reflink_mode = convert_reflink_mode(opts.and_then(|o| o.reflink_mode.as_deref()))?;
    let timeout = match opts {
        None => Some(DEFAULT_CLONE_TIMEOUT),
        Some(o) if o.no_timeout.unwrap_or(false) => None,
        Some(o) => match parse_optional_duration(o.timeout_ms, "cloneOptions.timeoutMs")? {
            Some(dur) => Some(dur),
            None => Some(DEFAULT_CLONE_TIMEOUT),
        },
    };
    Ok(CloneOptions {
        reflink_mode,
        timeout,
        cancel: cancel_token.map(NativeCancelToken::workspace_token),
    })
}

fn convert_lock_options(
    timeout_ms: Option<f64>,
    cancel_token: Option<&NativeCancelToken>,
) -> Result<LockOptions, WorkspaceError> {
    Ok(LockOptions {
        timeout: parse_optional_duration(timeout_ms, "lockTimeoutMs")?,
        cancel: cancel_token.map(NativeCancelToken::workspace_token),
    })
}

fn convert_checkout_strategy(strategy: Option<&str>) -> Result<CheckoutStrategy, WorkspaceError> {
    match strategy {
        None | Some("auto") => Ok(CheckoutStrategy::Auto),
        Some("cow-seed" | "cowSeed") => Ok(CheckoutStrategy::CowSeed),
        Some("git-worktree" | "gitWorktree") => Ok(CheckoutStrategy::GitWorktree),
        Some(other) => Err(WorkspaceError::InvalidRef(format!(
            "unknown CheckoutStrategy: {other:?} (expected \"auto\", \"cow-seed\", or \"git-worktree\")"
        ))),
    }
}

const fn strategy_as_str(strategy: CheckoutStrategy) -> &'static str {
    match strategy {
        CheckoutStrategy::Auto => "auto",
        CheckoutStrategy::CowSeed => "cow-seed",
        CheckoutStrategy::GitWorktree => "git-worktree",
    }
}

fn convert_seed_spec(spec: &NativeSeedSpec) -> SeedSpec {
    SeedSpec {
        namespace: spec.namespace.clone(),
        key: spec.key.clone(),
        env_var: spec.env_var.clone(),
        strip_paths: spec.strip_paths.clone().unwrap_or_default(),
    }
}

fn seed_spec_to_native(spec: &SeedSpec) -> NativeSeedSpec {
    NativeSeedSpec {
        namespace: spec.namespace.clone(),
        key: spec.key.clone(),
        env_var: spec.env_var.clone(),
        strip_paths: (!spec.strip_paths.is_empty()).then(|| spec.strip_paths.clone()),
    }
}

fn convert_checkout_mode(mode: &NativeCheckoutMode) -> Result<CheckoutMode, WorkspaceError> {
    let seed = mode.seed.as_ref().map(convert_seed_spec);
    match mode.mode.as_str() {
        "detached" => {
            let commit = mode.commit.clone().ok_or_else(|| {
                WorkspaceError::InvalidRef("detached checkout requires `commit`".to_owned())
            })?;
            Ok(CheckoutMode::Detached {
                commit,
                lease_id: mode.lease_id.clone(),
                seed,
            })
        }
        "branch" => {
            let name = mode.name.clone().ok_or_else(|| {
                WorkspaceError::InvalidRef("branch checkout requires `name`".to_owned())
            })?;
            Ok(CheckoutMode::Branch {
                name,
                base_ref: mode.base_ref.clone(),
                resume: mode.resume.unwrap_or(false),
                worktree_path: mode.worktree_path.as_ref().map(PathBuf::from),
                seed,
            })
        }
        "isolatedCommit" | "isolated-commit" => {
            let commit = mode.commit.clone().ok_or_else(|| {
                WorkspaceError::InvalidRef("isolatedCommit checkout requires `commit`".to_owned())
            })?;
            Ok(CheckoutMode::IsolatedCommit { commit, seed })
        }
        other => Err(WorkspaceError::InvalidRef(format!(
            "unknown CheckoutMode: {other:?} (expected \"detached\", \"branch\", or \"isolatedCommit\")"
        ))),
    }
}

fn checkout_mode_to_native(mode: &CheckoutMode) -> NativeCheckoutMode {
    match mode {
        CheckoutMode::Detached {
            commit,
            lease_id,
            seed,
        } => NativeCheckoutMode {
            mode: "detached".to_owned(),
            commit: Some(commit.clone()),
            lease_id: lease_id.clone(),
            name: None,
            base_ref: None,
            resume: None,
            worktree_path: None,
            seed: seed.as_ref().map(seed_spec_to_native),
        },
        CheckoutMode::Branch {
            name,
            base_ref,
            resume,
            worktree_path,
            seed,
        } => NativeCheckoutMode {
            mode: "branch".to_owned(),
            commit: None,
            lease_id: None,
            name: Some(name.clone()),
            base_ref: base_ref.clone(),
            resume: Some(*resume),
            worktree_path: worktree_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            seed: seed.as_ref().map(seed_spec_to_native),
        },
        CheckoutMode::IsolatedCommit { commit, seed } => NativeCheckoutMode {
            mode: "isolatedCommit".to_owned(),
            commit: Some(commit.clone()),
            lease_id: None,
            name: None,
            base_ref: None,
            resume: None,
            worktree_path: None,
            seed: seed.as_ref().map(seed_spec_to_native),
        },
    }
}

fn convert_workspace_config(
    config: &NativeGitWorkspaceConfig,
    cancel_token: Option<&NativeCancelToken>,
) -> Result<GitWorkspaceConfig, WorkspaceError> {
    let mut cfg = GitWorkspaceConfig::new(
        PathBuf::from(&config.repo_root),
        PathBuf::from(&config.state_dir),
    )
    .with_checkout_strategy(convert_checkout_strategy(
        config.checkout_strategy.as_deref(),
    )?);

    if let Some(ref wt_root) = config.worktrees_root {
        cfg = cfg.with_worktrees_root(PathBuf::from(wt_root));
    }
    if let Some(ref run_id) = config.run_id {
        cfg = cfg.with_run_id(run_id.clone());
    }
    if let Some(ref seed_root) = config.build_seed_cache_root {
        let locks_dir = PathBuf::from(&config.state_dir).join("locks");
        cfg = cfg.with_build_seed_cache(SeedCache::with_locks_dir(
            PathBuf::from(seed_root),
            locks_dir,
        ));
    }
    if let Some(ref author) = config.default_author {
        cfg = cfg.with_default_author(CommitAuthor {
            name: author.name.clone(),
            email: author.email.clone(),
        });
    }
    if let Some(t) = config.git_timeout {
        let total = parse_optional_duration(t.total_ms, "gitTimeout.totalMs")?;
        let inactivity = parse_optional_duration(t.inactivity_ms, "gitTimeout.inactivityMs")?;
        let progress = parse_optional_duration(t.progress_ms, "gitTimeout.progressMs")?;
        cfg = cfg.with_git_timeout(TimeoutPolicy {
            total,
            inactivity,
            progress,
        });
    }
    if let Some(cow_ms) = config.cow_timeout_ms {
        cfg = cfg.with_cow_timeout(parse_optional_duration(Some(cow_ms), "cowTimeoutMs")?);
    }
    if let Some(tok) = cancel_token {
        cfg = cfg.with_cancellation(tok.workspace_token());
    }
    Ok(cfg)
}

const fn convert_clone_outcome(outcome: CloneOutcome) -> NativeCloneOutcome {
    NativeCloneOutcome {
        used_cow: outcome.used_cow,
    }
}

// ============================================================================
// NativeCowFs
// ============================================================================

/// Native Copy-on-Write filesystem primitives (`clonefile(2)` / `FICLONE` / fallback).
#[napi]
#[derive(Debug, Clone, Copy, Default)]
pub struct NativeCowFs;

#[napi]
impl NativeCowFs {
    /// Clone a directory tree using native OS Copy-on-Write when available.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn clone_dir(
        src: String,
        dest: String,
        options: Option<NativeCloneOptions>,
        cancel_token: Option<&NativeCancelToken>,
    ) -> napi::Result<NativeCloneOutcome> {
        let opts = convert_clone_options(options.as_ref(), cancel_token)
            .map_err(|e| encode_workspace_error(&e))?;
        let outcome = CowFs::clone_dir(&PathBuf::from(src), &PathBuf::from(dest), &opts)
            .await
            .map_err(|e| encode_workspace_error(&e))?;
        Ok(convert_clone_outcome(outcome))
    }

    /// Clone a regular file using native OS Copy-on-Write when available.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn clone_file(
        src: String,
        dest: String,
        options: Option<NativeCloneOptions>,
        cancel_token: Option<&NativeCancelToken>,
    ) -> napi::Result<NativeCloneOutcome> {
        let opts = convert_clone_options(options.as_ref(), cancel_token)
            .map_err(|e| encode_workspace_error(&e))?;
        let outcome = CowFs::clone_file(&PathBuf::from(src), &PathBuf::from(dest), &opts)
            .await
            .map_err(|e| encode_workspace_error(&e))?;
        Ok(convert_clone_outcome(outcome))
    }

    /// Recursively restore owner write/traverse permissions so read-only trees can be removed.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn make_tree_removable(root: String) -> napi::Result<()> {
        let target = PathBuf::from(root);
        tokio::task::spawn_blocking(move || make_tree_removable(&target))
            .await
            .map_err(|err| {
                encode_workspace_error(&WorkspaceError::IoError(format!(
                    "make_tree_removable task failed: {err}"
                )))
            })
    }

    /// Compute SHA-256 digests for a set of relative lockfile paths inside `worktreeDir`.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn hash_lockfiles(
        worktree_dir: String,
        lockfiles: Vec<String>,
    ) -> napi::Result<HashMap<String, String>> {
        let refs: Vec<&str> = lockfiles.iter().map(String::as_str).collect();
        let map = hash_lockfiles(&PathBuf::from(worktree_dir), &refs)
            .await
            .map_err(|e| encode_workspace_error(&e))?;
        Ok(map.into_iter().collect())
    }

    /// Compute the deterministic SHA-256 hex seed cache key from toolchain/lockfile/profile inputs.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub fn compute_cache_seed_key(input: NativeCacheKeyInput) -> String {
        let sorted_hashes: BTreeMap<String, String> = input.lockfile_hashes.into_iter().collect();
        compute_cache_seed_key(&CacheKeyInput {
            toolchain_version: input.toolchain_version,
            lockfile_hashes: sorted_hashes,
            build_profile: input.build_profile,
        })
    }
}

// ============================================================================
// NativeSeedCache
// ============================================================================

/// Content-addressed Copy-on-Write seed cache guarded by cross-process OS file locks.
#[napi]
#[derive(Debug, Clone)]
pub struct NativeSeedCache {
    inner: SeedCache,
}

#[napi]
impl NativeSeedCache {
    /// Create a seed cache rooted at `rootDir` with optional custom `locksDir`.
    #[napi(constructor)]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(root_dir: String, locks_dir: Option<String>) -> Self {
        let inner = match locks_dir {
            Some(locks) if !locks.trim().is_empty() => SeedCache::with_locks_dir(root_dir, locks),
            _ => SeedCache::new(root_dir),
        };
        Self { inner }
    }

    /// Root directory of this seed store.
    #[napi(getter)]
    pub fn root_dir(&self) -> String {
        self.inner.root_dir().to_string_lossy().into_owned()
    }

    /// Lockfile directory used to serialize concurrent promotions and applications.
    #[napi(getter)]
    pub fn locks_dir(&self) -> String {
        self.inner.locks_dir().to_string_lossy().into_owned()
    }

    /// Compute and validate the canonical target path `<rootDir>/<namespace>/<key>`.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub fn get_seed_path(&self, namespace: String, key: String) -> napi::Result<String> {
        self.inner
            .get_seed_path(&namespace, &key)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| encode_workspace_error(&e))
    }

    /// Returns `true` if `root` contains any entry disallowed in a build-cache seed
    /// (`.git`, symlinks, hardlinks, special files, setuid/setgid/sticky bits).
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn has_disallowed_seed_entries(root: String) -> napi::Result<bool> {
        let target = PathBuf::from(root);
        tokio::task::spawn_blocking(move || has_disallowed_seed_entries(&target))
            .await
            .map_err(|err| {
                encode_workspace_error(&WorkspaceError::IoError(format!(
                    "has_disallowed_seed_entries task failed: {err}"
                )))
            })
    }

    /// Validate and normalize permissions on a freshly cloned build-cache seed tree.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn sanitize_cloned_seed_tree(root: String) -> napi::Result<()> {
        let target = PathBuf::from(root);
        let res = tokio::task::spawn_blocking(move || sanitize_cloned_seed_tree(&target))
            .await
            .map_err(|err| {
                encode_workspace_error(&WorkspaceError::IoError(format!(
                    "sanitize_cloned_seed_tree task failed: {err}"
                )))
            })?;
        res.map_err(|e| encode_workspace_error(&e))
    }

    /// Returns `true` iff a non-empty canonical seed directory exists for `(namespace, key)`.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn has_seed(&self, namespace: String, key: String) -> napi::Result<bool> {
        self.inner
            .has_seed(&namespace, &key)
            .await
            .map_err(|e| encode_workspace_error(&e))
    }

    /// Atomically promote `sourceDir` into the immutable seed cache under `(namespace, key)`.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn promote_seed(
        &self,
        namespace: String,
        key: String,
        source_dir: String,
        options: Option<NativeSeedPromoteOptions>,
        cancel_token: Option<&NativeCancelToken>,
    ) -> napi::Result<bool> {
        let clone_options = convert_clone_options(
            options.as_ref().and_then(|o| o.clone_options.as_ref()),
            cancel_token,
        )
        .map_err(|e| encode_workspace_error(&e))?;
        let lock_options = convert_lock_options(
            options.as_ref().and_then(|o| o.lock_timeout_ms),
            cancel_token,
        )
        .map_err(|e| encode_workspace_error(&e))?;
        let opts = SeedPromoteOptions {
            strip_paths: options
                .as_ref()
                .and_then(|o| o.strip_paths.clone())
                .unwrap_or_default(),
            skip_sanitize: options
                .as_ref()
                .and_then(|o| o.skip_sanitize)
                .unwrap_or(false),
            clone_options,
            lock_options,
        };
        self.inner
            .promote_from(&namespace, &key, &PathBuf::from(source_dir), &opts)
            .await
            .map_err(|e| encode_workspace_error(&e))
    }

    /// Hydrate `destDir` from the cached seed `(namespace, key)`.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn apply_seed(
        &self,
        namespace: String,
        key: String,
        dest_dir: String,
        options: Option<NativeSeedApplyOptions>,
        cancel_token: Option<&NativeCancelToken>,
    ) -> napi::Result<bool> {
        let clone_options = convert_clone_options(
            options.as_ref().and_then(|o| o.clone_options.as_ref()),
            cancel_token,
        )
        .map_err(|e| encode_workspace_error(&e))?;
        let lock_options = convert_lock_options(
            options.as_ref().and_then(|o| o.lock_timeout_ms),
            cancel_token,
        )
        .map_err(|e| encode_workspace_error(&e))?;
        let opts = SeedApplyOptions {
            strip_paths: options
                .as_ref()
                .and_then(|o| o.strip_paths.clone())
                .unwrap_or_default(),
            skip_validation: options
                .as_ref()
                .and_then(|o| o.skip_validation)
                .unwrap_or(false),
            clone_options,
            lock_options,
        };
        self.inner
            .seed_to(&namespace, &key, &PathBuf::from(dest_dir), &opts)
            .await
            .map_err(|e| encode_workspace_error(&e))
    }
}

// ============================================================================
// NativeWorkspaceLease & NativeGitWorkspace
// ============================================================================

/// RAII handle owning a checked-out Git worktree or isolated single-commit repository.
#[napi]
#[derive(Debug)]
pub struct NativeWorkspaceLease {
    lease: Arc<AsyncMutex<Option<WorkspaceLease>>>,
    lease_id: String,
    mode: NativeCheckoutMode,
    path: String,
    lease_root: String,
    base_commit: String,
    used_cow_checkout: bool,
    cache_dir: Option<String>,
    env: HashMap<String, String>,
    released: Arc<AtomicBool>,
    persisted: Arc<AtomicBool>,
}

impl NativeWorkspaceLease {
    fn from_lease(lease: WorkspaceLease) -> Self {
        let lease_id = lease.lease_id().to_owned();
        let mode = checkout_mode_to_native(lease.mode());
        let path = lease.path().to_string_lossy().into_owned();
        let lease_root = lease.lease_root().to_string_lossy().into_owned();
        let base_commit = lease.base_commit().to_owned();
        let used_cow_checkout = lease.used_cow_checkout();
        let cache_dir = lease.cache_dir().map(|p| p.to_string_lossy().into_owned());
        let env = lease
            .env()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let released = Arc::new(AtomicBool::new(lease.is_released()));
        let persisted = Arc::new(AtomicBool::new(false));
        Self {
            lease: Arc::new(AsyncMutex::new(Some(lease))),
            lease_id,
            mode,
            path,
            lease_root,
            base_commit,
            used_cow_checkout,
            cache_dir,
            env,
            released,
            persisted,
        }
    }

    fn persist_inner(&self) -> Result<String, WorkspaceError> {
        let mut guard = self.lease.try_lock().map_err(|_| {
            WorkspaceError::LockFailed(
                "cannot persist workspace lease while another async lease operation is active"
                    .to_owned(),
            )
        })?;
        if let Some(lease) = guard.take() {
            self.persisted.store(true, Ordering::SeqCst);
            self.released.store(true, Ordering::SeqCst);
            let retained = lease.persist();
            return Ok(retained.to_string_lossy().into_owned());
        }
        if self.persisted.load(Ordering::SeqCst) {
            return Ok(self.path.clone());
        }
        Err(WorkspaceError::InvalidRef(
            "cannot persist workspace lease after it has already been released".to_owned(),
        ))
    }
}

#[napi]
impl NativeWorkspaceLease {
    /// Unique identifier for this lease.
    #[napi(getter)]
    pub fn lease_id(&self) -> String {
        self.lease_id.clone()
    }

    /// Working tree directory path.
    #[napi(getter)]
    pub fn path(&self) -> String {
        self.path.clone()
    }

    /// Enclosing lease root directory.
    #[napi(getter)]
    pub fn lease_root(&self) -> String {
        self.lease_root.clone()
    }

    /// Checkout mode used to provision this lease.
    #[napi(getter)]
    pub fn mode(&self) -> NativeCheckoutMode {
        self.mode.clone()
    }

    /// Resolved commit SHA that this checkout started from.
    #[napi(getter)]
    pub fn base_commit(&self) -> String {
        self.base_commit.clone()
    }

    /// Whether copy-on-write commit-seed acceleration populated this checkout.
    #[napi(getter)]
    pub fn used_cow_checkout(&self) -> bool {
        self.used_cow_checkout
    }

    /// Optional hydrated build-cache directory associated with this lease.
    #[napi(getter)]
    pub fn cache_dir(&self) -> Option<String> {
        self.cache_dir.clone()
    }

    /// Environment variables exported for this lease (e.g. build-cache env var).
    #[napi(getter)]
    pub fn env(&self) -> HashMap<String, String> {
        self.env.clone()
    }

    /// Whether `release()` or `persist()` has already been called.
    #[napi(getter)]
    pub fn is_released(&self) -> bool {
        self.released.load(Ordering::SeqCst)
    }

    /// Verify `.git` pointer integrity (and shallow/alternates isolation for `isolatedCommit`).
    #[napi]
    pub async fn validate(&self) -> napi::Result<()> {
        let guard = self.lease.lock().await;
        let lease = guard.as_ref().ok_or_else(|| {
            encode_workspace_error(&WorkspaceError::InvalidRef(
                "workspace lease has already been released or persisted".to_owned(),
            ))
        })?;
        lease
            .validate()
            .await
            .map_err(|e| encode_workspace_error(&e))
    }

    /// Stage all changes (unstage optional `excludePaths`), validate `.git` integrity,
    /// and commit if the index has staged changes. Returns the new commit SHA or `null`.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn commit_changes(
        &self,
        message: String,
        author: Option<NativeCommitAuthor>,
        exclude_paths: Option<Vec<String>>,
    ) -> napi::Result<Option<String>> {
        let guard = self.lease.lock().await;
        let lease = guard.as_ref().ok_or_else(|| {
            encode_workspace_error(&WorkspaceError::InvalidRef(
                "workspace lease has already been released or persisted".to_owned(),
            ))
        })?;
        let rust_author = author.map(|a| CommitAuthor {
            name: a.name,
            email: a.email,
        });
        let excludes = exclude_paths.unwrap_or_default();
        let exclude_refs: Vec<&str> = excludes.iter().map(String::as_str).collect();
        lease
            .commit_changes(&message, rust_author.as_ref(), &exclude_refs)
            .await
            .map_err(|e| encode_workspace_error(&e))
    }

    /// Retain this worktree on disk (disarming RAII cleanup) and return the working tree path.
    #[napi]
    pub fn persist(&self) -> napi::Result<String> {
        self.persist_inner().map_err(|e| encode_workspace_error(&e))
    }

    /// Asynchronously tear down this workspace lease and clean up administrative metadata.
    #[napi]
    pub async fn release(&self) -> napi::Result<()> {
        let lease_opt = {
            let mut guard = self.lease.lock().await;
            guard.take()
        };
        self.released.store(true, Ordering::SeqCst);
        if let Some(lease) = lease_opt {
            lease
                .release()
                .await
                .map_err(|e| encode_workspace_error(&e))?;
        }
        Ok(())
    }
}

/// Unified Git workspace manager backed by OS file locks and Copy-on-Write commit/build seeds.
#[napi]
#[derive(Debug, Clone)]
pub struct NativeGitWorkspace {
    inner: GitWorkspace,
}

#[napi]
impl NativeGitWorkspace {
    /// Create a new [`NativeGitWorkspace`] from configuration.
    #[napi(constructor)]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(
        config: NativeGitWorkspaceConfig,
        cancel_token: Option<&NativeCancelToken>,
    ) -> napi::Result<NativeGitWorkspace> {
        let cfg = convert_workspace_config(&config, cancel_token)
            .map_err(|e| encode_workspace_error(&e))?;
        Ok(Self {
            inner: GitWorkspace::new(cfg),
        })
    }

    #[napi(getter)]
    pub fn repo_root(&self) -> String {
        self.inner.repo_root().to_string_lossy().into_owned()
    }

    #[napi(getter)]
    pub fn state_dir(&self) -> String {
        self.inner.state_dir().to_string_lossy().into_owned()
    }

    #[napi(getter)]
    pub fn worktrees_root(&self) -> String {
        self.inner.worktrees_root().to_string_lossy().into_owned()
    }

    #[napi(getter)]
    pub fn run_id(&self) -> String {
        self.inner.run_id().to_owned()
    }

    #[napi(getter)]
    pub fn strategy(&self) -> String {
        strategy_as_str(self.inner.strategy()).to_owned()
    }

    /// Provision a workspace according to `mode` and return an RAII [`NativeWorkspaceLease`].
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn checkout(&self, mode: NativeCheckoutMode) -> napi::Result<NativeWorkspaceLease> {
        let rust_mode = convert_checkout_mode(&mode).map_err(|e| encode_workspace_error(&e))?;
        let lease = self
            .inner
            .checkout(rust_mode)
            .await
            .map_err(|e| encode_workspace_error(&e))?;
        Ok(NativeWorkspaceLease::from_lease(lease))
    }

    /// Remove a worktree directory cleanly under the repository OS lock.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn remove_worktree(&self, worktree_path: String) -> napi::Result<()> {
        self.inner
            .remove_worktree(&PathBuf::from(worktree_path))
            .await
            .map_err(|e| encode_workspace_error(&e))
    }

    /// Prune orphaned directories under `worktreesRoot`, preserving active leases.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn prune_orphans(
        &self,
        options: Option<NativePruneOrphansOptions>,
    ) -> napi::Result<Vec<String>> {
        let max_age = parse_optional_duration(
            options.as_ref().and_then(|o| o.max_age_ms),
            "pruneOrphans.maxAgeMs",
        )
        .map_err(|e| encode_workspace_error(&e))?;
        let opts = PruneOrphansOptions {
            include_branches: options
                .as_ref()
                .and_then(|o| o.include_branches)
                .unwrap_or(false),
            max_age,
        };
        let pruned = self
            .inner
            .prune_orphans(&opts)
            .await
            .map_err(|e| encode_workspace_error(&e))?;
        Ok(pruned
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect())
    }

    /// Clean up run worktrees (when no leases are active) and optionally remove seed caches.
    #[napi]
    #[allow(clippy::needless_pass_by_value)]
    pub async fn dispose(&self, options: Option<NativeDisposeOptions>) -> napi::Result<()> {
        let opts = DisposeOptions {
            remove_seeds: options
                .as_ref()
                .and_then(|o| o.remove_seeds)
                .unwrap_or(false),
        };
        self.inner
            .dispose(&opts)
            .await
            .map_err(|e| encode_workspace_error(&e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_mode_conversion_handles_all_variants_and_rejects_invalid() {
        let detached = convert_checkout_mode(&NativeCheckoutMode {
            mode: "detached".into(),
            commit: Some("HEAD".into()),
            lease_id: Some("lease-1".into()),
            name: None,
            base_ref: None,
            resume: None,
            worktree_path: None,
            seed: None,
        })
        .unwrap();
        assert!(matches!(detached, CheckoutMode::Detached { .. }));
        assert_eq!(checkout_mode_to_native(&detached).mode, "detached");

        let branch = convert_checkout_mode(&NativeCheckoutMode {
            mode: "branch".into(),
            commit: None,
            lease_id: None,
            name: Some("feat/x".into()),
            base_ref: Some("main".into()),
            resume: Some(true),
            worktree_path: None,
            seed: None,
        })
        .unwrap();
        assert!(matches!(branch, CheckoutMode::Branch { resume: true, .. }));
        assert_eq!(checkout_mode_to_native(&branch).mode, "branch");

        let isolated = convert_checkout_mode(&NativeCheckoutMode {
            mode: "isolatedCommit".into(),
            commit: Some("HEAD".into()),
            lease_id: None,
            name: None,
            base_ref: None,
            resume: None,
            worktree_path: None,
            seed: None,
        })
        .unwrap();
        assert!(matches!(isolated, CheckoutMode::IsolatedCommit { .. }));
        assert_eq!(checkout_mode_to_native(&isolated).mode, "isolatedCommit");

        let bad = convert_checkout_mode(&NativeCheckoutMode {
            mode: "unknown".into(),
            commit: None,
            lease_id: None,
            name: None,
            base_ref: None,
            resume: None,
            worktree_path: None,
            seed: None,
        })
        .unwrap_err();
        assert_eq!(bad.code(), "WORKSPACE_INVALID_REF");
    }

    #[test]
    fn reflink_and_strategy_conversions_validate_inputs() {
        assert_eq!(convert_reflink_mode(None).unwrap(), ReflinkMode::Auto);
        assert_eq!(
            convert_reflink_mode(Some("always")).unwrap(),
            ReflinkMode::Always
        );
        assert_eq!(
            convert_reflink_mode(Some("bogus")).unwrap_err().code(),
            "WORKSPACE_COW_FAILED"
        );

        assert_eq!(
            convert_checkout_strategy(Some("cow-seed")).unwrap(),
            CheckoutStrategy::CowSeed
        );
        assert_eq!(
            convert_checkout_strategy(Some("git-worktree")).unwrap(),
            CheckoutStrategy::GitWorktree
        );
        assert_eq!(
            convert_checkout_strategy(Some("invalid"))
                .unwrap_err()
                .code(),
            "WORKSPACE_INVALID_REF"
        );
    }

    #[test]
    fn cache_seed_key_is_deterministic_regardless_of_map_order() {
        let mut h1 = HashMap::new();
        h1.insert("Cargo.lock".into(), "aaa".into());
        h1.insert("package-lock.json".into(), "bbb".into());

        let mut h2 = HashMap::new();
        h2.insert("package-lock.json".into(), "bbb".into());
        h2.insert("Cargo.lock".into(), "aaa".into());

        let k1 = NativeCowFs::compute_cache_seed_key(NativeCacheKeyInput {
            toolchain_version: "rustc-1.88".into(),
            lockfile_hashes: h1,
            build_profile: "release".into(),
        });
        let k2 = NativeCowFs::compute_cache_seed_key(NativeCacheKeyInput {
            toolchain_version: "rustc-1.88".into(),
            lockfile_hashes: h2,
            build_profile: "release".into(),
        });
        assert_eq!(k1, k2);
        assert_eq!(k1.len(), 64);
    }
}
