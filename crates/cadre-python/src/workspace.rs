//! `PyO3` bindings for `cadre-workspace`.
//!
//! Exposes `PyCowFs`, `PySeedCache`, `PyGitWorkspace`, and `PyWorkspaceLease`
//! with structured `.code` preservation, GIL release on all I/O operations, and
//! cooperative cancellation via `PyCancelToken`.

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
use pyo3::prelude::*;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use crate::cancel::PyCancelToken;
use crate::error::encode_workspace_error;
use crate::json::{json_to_py, py_to_json};
use crate::runtime;
use crate::sandbox::WireTimeoutPolicy;

// ============================================================================
// Wire DTOs
// ============================================================================

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireCloneOptions {
    #[serde(default)]
    reflink_mode: Option<String>,
    #[serde(default)]
    timeout_ms: Option<f64>,
    #[serde(default)]
    no_timeout: Option<bool>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireCloneOutcome {
    used_cow: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireSeedPromoteOptions {
    #[serde(default)]
    strip_paths: Option<Vec<String>>,
    #[serde(default)]
    skip_sanitize: Option<bool>,
    #[serde(default)]
    clone_options: Option<WireCloneOptions>,
    #[serde(default)]
    lock_timeout_ms: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireSeedApplyOptions {
    #[serde(default)]
    strip_paths: Option<Vec<String>>,
    #[serde(default)]
    skip_validation: Option<bool>,
    #[serde(default)]
    clone_options: Option<WireCloneOptions>,
    #[serde(default)]
    lock_timeout_ms: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireCommitAuthor {
    name: String,
    email: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireSeedSpec {
    namespace: String,
    key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    env_var: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    strip_paths: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WireCheckoutMode {
    mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lease_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seed: Option<WireSeedSpec>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireGitWorkspaceConfig {
    repo_root: String,
    state_dir: String,
    #[serde(default)]
    worktrees_root: Option<String>,
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    checkout_strategy: Option<String>,
    #[serde(default)]
    build_seed_cache_root: Option<String>,
    #[serde(default)]
    default_author: Option<WireCommitAuthor>,
    #[serde(default)]
    git_timeout: Option<WireTimeoutPolicy>,
    #[serde(default)]
    cow_timeout_ms: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WirePruneOrphansOptions {
    #[serde(default)]
    include_branches: Option<bool>,
    #[serde(default)]
    max_age_ms: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireDisposeOptions {
    #[serde(default)]
    remove_seeds: Option<bool>,
}

// ============================================================================
// Conversion helpers
// ============================================================================

fn parse_wire<T: serde::de::DeserializeOwned>(
    obj: &Bound<'_, PyAny>,
    context: &str,
) -> Result<T, WorkspaceError> {
    let val = py_to_json(obj)
        .map_err(|e| WorkspaceError::InvalidRef(format!("invalid {context}: {e}")))?;
    serde_json::from_value(val)
        .map_err(|e| WorkspaceError::InvalidRef(format!("invalid {context}: {e}")))
}

fn to_py_wire<T: Serialize>(py: Python<'_>, value: &T) -> PyResult<Py<PyAny>> {
    let json = serde_json::to_value(value).map_err(|e| {
        encode_workspace_error(&WorkspaceError::IoError(format!(
            "failed to serialize workspace result: {e}"
        )))
    })?;
    Ok(json_to_py(py, &json)?.unbind())
}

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
    opts: Option<&WireCloneOptions>,
    cancel_token: Option<&PyCancelToken>,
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
        cancel: cancel_token.map(PyCancelToken::workspace_token),
    })
}

fn convert_lock_options(
    timeout_ms: Option<f64>,
    cancel_token: Option<&PyCancelToken>,
) -> Result<LockOptions, WorkspaceError> {
    Ok(LockOptions {
        timeout: parse_optional_duration(timeout_ms, "lockTimeoutMs")?,
        cancel: cancel_token.map(PyCancelToken::workspace_token),
    })
}

fn convert_checkout_strategy(strategy: Option<&str>) -> Result<CheckoutStrategy, WorkspaceError> {
    match strategy {
        None | Some("auto") => Ok(CheckoutStrategy::Auto),
        Some("cow-seed" | "cowSeed" | "cow_seed") => Ok(CheckoutStrategy::CowSeed),
        Some("git-worktree" | "gitWorktree" | "git_worktree") => Ok(CheckoutStrategy::GitWorktree),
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

fn convert_seed_spec(spec: &WireSeedSpec) -> SeedSpec {
    SeedSpec {
        namespace: spec.namespace.clone(),
        key: spec.key.clone(),
        env_var: spec.env_var.clone(),
        strip_paths: spec.strip_paths.clone().unwrap_or_default(),
    }
}

fn seed_spec_to_wire(spec: &SeedSpec) -> WireSeedSpec {
    WireSeedSpec {
        namespace: spec.namespace.clone(),
        key: spec.key.clone(),
        env_var: spec.env_var.clone(),
        strip_paths: (!spec.strip_paths.is_empty()).then(|| spec.strip_paths.clone()),
    }
}

fn convert_checkout_mode(mode: &WireCheckoutMode) -> Result<CheckoutMode, WorkspaceError> {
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
        "isolatedCommit" | "isolated-commit" | "isolated_commit" => {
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

fn checkout_mode_to_wire(mode: &CheckoutMode) -> WireCheckoutMode {
    match mode {
        CheckoutMode::Detached {
            commit,
            lease_id,
            seed,
        } => WireCheckoutMode {
            mode: "detached".to_owned(),
            commit: Some(commit.clone()),
            lease_id: lease_id.clone(),
            name: None,
            base_ref: None,
            resume: None,
            worktree_path: None,
            seed: seed.as_ref().map(seed_spec_to_wire),
        },
        CheckoutMode::Branch {
            name,
            base_ref,
            resume,
            worktree_path,
            seed,
        } => WireCheckoutMode {
            mode: "branch".to_owned(),
            commit: None,
            lease_id: None,
            name: Some(name.clone()),
            base_ref: base_ref.clone(),
            resume: Some(*resume),
            worktree_path: worktree_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            seed: seed.as_ref().map(seed_spec_to_wire),
        },
        CheckoutMode::IsolatedCommit { commit, seed } => WireCheckoutMode {
            mode: "isolatedCommit".to_owned(),
            commit: Some(commit.clone()),
            lease_id: None,
            name: None,
            base_ref: None,
            resume: None,
            worktree_path: None,
            seed: seed.as_ref().map(seed_spec_to_wire),
        },
    }
}

fn convert_workspace_config(
    config: &WireGitWorkspaceConfig,
    cancel_token: Option<&PyCancelToken>,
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

const fn convert_clone_outcome(outcome: CloneOutcome) -> WireCloneOutcome {
    WireCloneOutcome {
        used_cow: outcome.used_cow,
    }
}

// ============================================================================
// PyCowFs
// ============================================================================

/// Native Copy-on-Write filesystem primitives (`clonefile(2)` / `FICLONE` / fallback).
#[pyclass(name = "PyCowFs", frozen)]
#[derive(Debug, Clone, Copy, Default)]
pub struct PyCowFs;

#[pymethods]
impl PyCowFs {
    /// Clone a directory tree using native OS Copy-on-Write when available.
    #[staticmethod]
    #[pyo3(signature = (src, dest, options=None, cancel_token=None))]
    pub fn clone_dir(
        py: Python<'_>,
        src: &str,
        dest: &str,
        options: Option<&Bound<'_, PyAny>>,
        cancel_token: Option<&PyCancelToken>,
    ) -> PyResult<Py<PyAny>> {
        let wire_opts: Option<WireCloneOptions> = match options {
            Some(o) if !o.is_none() => {
                Some(parse_wire(o, "CloneOptions").map_err(|e| encode_workspace_error(&e))?)
            }
            _ => None,
        };
        let opts = convert_clone_options(wire_opts.as_ref(), cancel_token)
            .map_err(|e| encode_workspace_error(&e))?;
        let src_path = PathBuf::from(src);
        let dest_path = PathBuf::from(dest);
        let outcome = runtime::block_on(py, async move {
            CowFs::clone_dir(&src_path, &dest_path, &opts).await
        })
        .map_err(|e| encode_workspace_error(&e))?;
        to_py_wire(py, &convert_clone_outcome(outcome))
    }

    /// Clone a regular file using native OS Copy-on-Write when available.
    #[staticmethod]
    #[pyo3(signature = (src, dest, options=None, cancel_token=None))]
    pub fn clone_file(
        py: Python<'_>,
        src: &str,
        dest: &str,
        options: Option<&Bound<'_, PyAny>>,
        cancel_token: Option<&PyCancelToken>,
    ) -> PyResult<Py<PyAny>> {
        let wire_opts: Option<WireCloneOptions> = match options {
            Some(o) if !o.is_none() => {
                Some(parse_wire(o, "CloneOptions").map_err(|e| encode_workspace_error(&e))?)
            }
            _ => None,
        };
        let opts = convert_clone_options(wire_opts.as_ref(), cancel_token)
            .map_err(|e| encode_workspace_error(&e))?;
        let src_path = PathBuf::from(src);
        let dest_path = PathBuf::from(dest);
        let outcome = runtime::block_on(py, async move {
            CowFs::clone_file(&src_path, &dest_path, &opts).await
        })
        .map_err(|e| encode_workspace_error(&e))?;
        to_py_wire(py, &convert_clone_outcome(outcome))
    }

    /// Recursively restore owner write/traverse permissions so read-only trees can be removed.
    #[staticmethod]
    pub fn make_tree_removable(py: Python<'_>, root: &str) {
        let target = PathBuf::from(root);
        py.detach(move || make_tree_removable(&target));
    }

    /// Compute SHA-256 digests for a list of relative lockfile paths inside `worktree_dir`.
    #[staticmethod]
    #[allow(clippy::needless_pass_by_value)]
    pub fn hash_lockfiles(
        py: Python<'_>,
        worktree_dir: &str,
        lockfiles: Vec<String>,
    ) -> PyResult<HashMap<String, String>> {
        let dir = PathBuf::from(worktree_dir);
        let map = runtime::block_on(py, async move {
            let refs: Vec<&str> = lockfiles.iter().map(String::as_str).collect();
            hash_lockfiles(&dir, &refs).await
        })
        .map_err(|e| encode_workspace_error(&e))?;
        Ok(map.into_iter().collect())
    }

    /// Compute the deterministic SHA-256 hex seed cache key from toolchain/lockfile/profile inputs.
    #[staticmethod]
    #[allow(clippy::needless_pass_by_value)]
    pub fn compute_cache_seed_key(
        toolchain_version: String,
        lockfile_hashes: HashMap<String, String>,
        build_profile: String,
    ) -> String {
        let sorted_hashes: BTreeMap<String, String> = lockfile_hashes.into_iter().collect();
        compute_cache_seed_key(&CacheKeyInput {
            toolchain_version,
            lockfile_hashes: sorted_hashes,
            build_profile,
        })
    }
}

// ============================================================================
// PySeedCache
// ============================================================================

/// Content-addressed Copy-on-Write seed cache guarded by cross-process OS file locks.
#[pyclass(name = "PySeedCache", frozen)]
#[derive(Debug, Clone)]
pub struct PySeedCache {
    inner: SeedCache,
}

#[pymethods]
impl PySeedCache {
    /// Create a seed cache rooted at `root_dir` with optional custom `locks_dir`.
    #[new]
    #[pyo3(signature = (root_dir, locks_dir=None))]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new(root_dir: String, locks_dir: Option<String>) -> Self {
        let inner = match locks_dir {
            Some(locks) if !locks.trim().is_empty() => SeedCache::with_locks_dir(root_dir, locks),
            _ => SeedCache::new(root_dir),
        };
        Self { inner }
    }

    /// Root directory of this seed store.
    #[getter]
    pub fn root_dir(&self) -> String {
        self.inner.root_dir().to_string_lossy().into_owned()
    }

    /// Lockfile directory used to serialize concurrent promotions and applications.
    #[getter]
    pub fn locks_dir(&self) -> String {
        self.inner.locks_dir().to_string_lossy().into_owned()
    }

    /// Compute and validate the canonical target path `<root_dir>/<namespace>/<key>`.
    pub fn get_seed_path(&self, namespace: &str, key: &str) -> PyResult<String> {
        self.inner
            .get_seed_path(namespace, key)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| encode_workspace_error(&e))
    }

    /// Returns `True` if `root` contains any entry disallowed in a build-cache seed.
    #[staticmethod]
    pub fn has_disallowed_seed_entries(py: Python<'_>, root: &str) -> bool {
        let target = PathBuf::from(root);
        py.detach(move || has_disallowed_seed_entries(&target))
    }

    /// Validate and normalize permissions on a freshly cloned build-cache seed tree.
    #[staticmethod]
    pub fn sanitize_cloned_seed_tree(py: Python<'_>, root: &str) -> PyResult<()> {
        let target = PathBuf::from(root);
        py.detach(move || sanitize_cloned_seed_tree(&target))
            .map_err(|e| encode_workspace_error(&e))
    }

    /// Returns `True` iff a non-empty canonical seed directory exists for `(namespace, key)`.
    pub fn has_seed(&self, py: Python<'_>, namespace: &str, key: &str) -> PyResult<bool> {
        let inner = self.inner.clone();
        let ns = namespace.to_owned();
        let k = key.to_owned();
        runtime::block_on(py, async move { inner.has_seed(&ns, &k).await })
            .map_err(|e| encode_workspace_error(&e))
    }

    /// Atomically promote `source_dir` into the immutable seed cache under `(namespace, key)`.
    #[pyo3(signature = (namespace, key, source_dir, options=None, cancel_token=None))]
    pub fn promote_seed(
        &self,
        py: Python<'_>,
        namespace: &str,
        key: &str,
        source_dir: &str,
        options: Option<&Bound<'_, PyAny>>,
        cancel_token: Option<&PyCancelToken>,
    ) -> PyResult<bool> {
        let wire_opts: Option<WireSeedPromoteOptions> = match options {
            Some(o) if !o.is_none() => {
                Some(parse_wire(o, "SeedPromoteOptions").map_err(|e| encode_workspace_error(&e))?)
            }
            _ => None,
        };
        let clone_options = convert_clone_options(
            wire_opts.as_ref().and_then(|o| o.clone_options.as_ref()),
            cancel_token,
        )
        .map_err(|e| encode_workspace_error(&e))?;
        let lock_options = convert_lock_options(
            wire_opts.as_ref().and_then(|o| o.lock_timeout_ms),
            cancel_token,
        )
        .map_err(|e| encode_workspace_error(&e))?;
        let opts = SeedPromoteOptions {
            strip_paths: wire_opts
                .as_ref()
                .and_then(|o| o.strip_paths.clone())
                .unwrap_or_default(),
            skip_sanitize: wire_opts
                .as_ref()
                .and_then(|o| o.skip_sanitize)
                .unwrap_or(false),
            clone_options,
            lock_options,
        };
        let inner = self.inner.clone();
        let ns = namespace.to_owned();
        let k = key.to_owned();
        let src = PathBuf::from(source_dir);
        runtime::block_on(
            py,
            async move { inner.promote_from(&ns, &k, &src, &opts).await },
        )
        .map_err(|e| encode_workspace_error(&e))
    }

    /// Hydrate `dest_dir` from the cached seed `(namespace, key)`.
    #[pyo3(signature = (namespace, key, dest_dir, options=None, cancel_token=None))]
    pub fn apply_seed(
        &self,
        py: Python<'_>,
        namespace: &str,
        key: &str,
        dest_dir: &str,
        options: Option<&Bound<'_, PyAny>>,
        cancel_token: Option<&PyCancelToken>,
    ) -> PyResult<bool> {
        let wire_opts: Option<WireSeedApplyOptions> = match options {
            Some(o) if !o.is_none() => {
                Some(parse_wire(o, "SeedApplyOptions").map_err(|e| encode_workspace_error(&e))?)
            }
            _ => None,
        };
        let clone_options = convert_clone_options(
            wire_opts.as_ref().and_then(|o| o.clone_options.as_ref()),
            cancel_token,
        )
        .map_err(|e| encode_workspace_error(&e))?;
        let lock_options = convert_lock_options(
            wire_opts.as_ref().and_then(|o| o.lock_timeout_ms),
            cancel_token,
        )
        .map_err(|e| encode_workspace_error(&e))?;
        let opts = SeedApplyOptions {
            strip_paths: wire_opts
                .as_ref()
                .and_then(|o| o.strip_paths.clone())
                .unwrap_or_default(),
            skip_validation: wire_opts
                .as_ref()
                .and_then(|o| o.skip_validation)
                .unwrap_or(false),
            clone_options,
            lock_options,
        };
        let inner = self.inner.clone();
        let ns = namespace.to_owned();
        let k = key.to_owned();
        let dest = PathBuf::from(dest_dir);
        runtime::block_on(
            py,
            async move { inner.seed_to(&ns, &k, &dest, &opts).await },
        )
        .map_err(|e| encode_workspace_error(&e))
    }
}

// ============================================================================
// PyWorkspaceLease & PyGitWorkspace
// ============================================================================

/// RAII handle owning a checked-out Git worktree or isolated single-commit repository.
#[pyclass(name = "PyWorkspaceLease", frozen)]
#[derive(Debug)]
pub struct PyWorkspaceLease {
    lease: Arc<AsyncMutex<Option<WorkspaceLease>>>,
    lease_id: String,
    mode: WireCheckoutMode,
    path: String,
    lease_root: String,
    base_commit: String,
    used_cow_checkout: bool,
    cache_dir: Option<String>,
    env: HashMap<String, String>,
    released: Arc<AtomicBool>,
    persisted: Arc<AtomicBool>,
}

impl PyWorkspaceLease {
    fn from_lease(lease: WorkspaceLease) -> Self {
        let lease_id = lease.lease_id().to_owned();
        let mode = checkout_mode_to_wire(lease.mode());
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
}

#[pymethods]
impl PyWorkspaceLease {
    /// Unique identifier for this lease.
    #[getter]
    pub fn lease_id(&self) -> String {
        self.lease_id.clone()
    }

    /// Working tree directory path.
    #[getter]
    pub fn path(&self) -> String {
        self.path.clone()
    }

    /// Enclosing lease root directory.
    #[getter]
    pub fn lease_root(&self) -> String {
        self.lease_root.clone()
    }

    /// Checkout mode dictionary used to provision this lease.
    #[getter]
    pub fn mode(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_py_wire(py, &self.mode)
    }

    /// Resolved commit SHA that this checkout started from.
    #[getter]
    pub fn base_commit(&self) -> String {
        self.base_commit.clone()
    }

    /// Whether copy-on-write commit-seed acceleration populated this checkout.
    #[getter]
    pub const fn used_cow_checkout(&self) -> bool {
        self.used_cow_checkout
    }

    /// Optional hydrated build-cache directory associated with this lease.
    #[getter]
    pub fn cache_dir(&self) -> Option<String> {
        self.cache_dir.clone()
    }

    /// Environment variables exported for this lease (e.g. build-cache env var).
    #[getter]
    pub fn env(&self) -> HashMap<String, String> {
        self.env.clone()
    }

    /// Whether `release()` or `persist()` has already been called.
    #[getter]
    pub fn is_released(&self) -> bool {
        self.released.load(Ordering::SeqCst)
    }

    /// Verify `.git` pointer integrity (and shallow/alternates isolation for `isolatedCommit`).
    pub fn validate(&self, py: Python<'_>) -> PyResult<()> {
        let lease_slot = Arc::clone(&self.lease);
        runtime::block_on(py, async move {
            let guard = lease_slot.lock().await;
            let lease = guard.as_ref().ok_or_else(|| {
                WorkspaceError::InvalidRef(
                    "workspace lease has already been released or persisted".to_owned(),
                )
            })?;
            lease.validate().await
        })
        .map_err(|e| encode_workspace_error(&e))
    }

    /// Stage all changes, validate `.git` integrity, and commit if staged changes exist.
    #[pyo3(signature = (message, author=None, exclude_paths=None))]
    #[allow(clippy::needless_pass_by_value)]
    pub fn commit_changes(
        &self,
        py: Python<'_>,
        message: String,
        author: Option<&Bound<'_, PyAny>>,
        exclude_paths: Option<Vec<String>>,
    ) -> PyResult<Option<String>> {
        let rust_author = match author {
            Some(a) if !a.is_none() => {
                let wire: WireCommitAuthor =
                    parse_wire(a, "CommitAuthor").map_err(|e| encode_workspace_error(&e))?;
                Some(CommitAuthor {
                    name: wire.name,
                    email: wire.email,
                })
            }
            _ => None,
        };
        let excludes = exclude_paths.unwrap_or_default();
        let lease_slot = Arc::clone(&self.lease);
        runtime::block_on(py, async move {
            let guard = lease_slot.lock().await;
            let lease = guard.as_ref().ok_or_else(|| {
                WorkspaceError::InvalidRef(
                    "workspace lease has already been released or persisted".to_owned(),
                )
            })?;
            let refs: Vec<&str> = excludes.iter().map(String::as_str).collect();
            lease
                .commit_changes(&message, rust_author.as_ref(), &refs)
                .await
        })
        .map_err(|e| encode_workspace_error(&e))
    }

    /// Retain this worktree on disk (disarming RAII cleanup) and return the working tree path.
    pub fn persist(&self) -> PyResult<String> {
        let mut guard = self.lease.try_lock().map_err(|_| {
            encode_workspace_error(&WorkspaceError::LockFailed(
                "cannot persist workspace lease while another lease operation is active".to_owned(),
            ))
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
        Err(encode_workspace_error(&WorkspaceError::InvalidRef(
            "cannot persist workspace lease after it has already been released".to_owned(),
        )))
    }

    /// Tear down this workspace lease and clean up administrative metadata (releases the GIL).
    pub fn release(&self, py: Python<'_>) -> PyResult<()> {
        let lease_slot = Arc::clone(&self.lease);
        let released = Arc::clone(&self.released);
        runtime::block_on(py, async move {
            let lease_opt = {
                let mut guard = lease_slot.lock().await;
                guard.take()
            };
            released.store(true, Ordering::SeqCst);
            if let Some(lease) = lease_opt {
                lease.release().await?;
            }
            Ok(())
        })
        .map_err(|e| encode_workspace_error(&e))
    }
}

/// Unified Git workspace manager backed by OS file locks and Copy-on-Write commit/build seeds.
#[pyclass(name = "PyGitWorkspace", frozen)]
#[derive(Debug, Clone)]
pub struct PyGitWorkspace {
    inner: GitWorkspace,
}

#[pymethods]
impl PyGitWorkspace {
    /// Create a new [`PyGitWorkspace`] from configuration dictionary.
    #[new]
    #[pyo3(signature = (config, cancel_token=None))]
    pub fn new(config: &Bound<'_, PyAny>, cancel_token: Option<&PyCancelToken>) -> PyResult<Self> {
        let wire: WireGitWorkspaceConfig =
            parse_wire(config, "GitWorkspaceConfig").map_err(|e| encode_workspace_error(&e))?;
        let cfg = convert_workspace_config(&wire, cancel_token)
            .map_err(|e| encode_workspace_error(&e))?;
        Ok(Self {
            inner: GitWorkspace::new(cfg),
        })
    }

    #[getter]
    pub fn repo_root(&self) -> String {
        self.inner.repo_root().to_string_lossy().into_owned()
    }

    #[getter]
    pub fn state_dir(&self) -> String {
        self.inner.state_dir().to_string_lossy().into_owned()
    }

    #[getter]
    pub fn worktrees_root(&self) -> String {
        self.inner.worktrees_root().to_string_lossy().into_owned()
    }

    #[getter]
    pub fn run_id(&self) -> String {
        self.inner.run_id().to_owned()
    }

    #[getter]
    pub fn strategy(&self) -> String {
        strategy_as_str(self.inner.strategy()).to_owned()
    }

    /// Provision a workspace according to `mode` and return an RAII [`PyWorkspaceLease`].
    pub fn checkout(&self, py: Python<'_>, mode: &Bound<'_, PyAny>) -> PyResult<PyWorkspaceLease> {
        let wire_mode: WireCheckoutMode =
            parse_wire(mode, "CheckoutMode").map_err(|e| encode_workspace_error(&e))?;
        let rust_mode =
            convert_checkout_mode(&wire_mode).map_err(|e| encode_workspace_error(&e))?;
        let inner = self.inner.clone();
        let lease = runtime::block_on(py, async move { inner.checkout(rust_mode).await })
            .map_err(|e| encode_workspace_error(&e))?;
        Ok(PyWorkspaceLease::from_lease(lease))
    }

    /// Remove a worktree directory cleanly under the repository OS lock.
    pub fn remove_worktree(&self, py: Python<'_>, worktree_path: &str) -> PyResult<()> {
        let inner = self.inner.clone();
        let path = PathBuf::from(worktree_path);
        runtime::block_on(py, async move { inner.remove_worktree(&path).await })
            .map_err(|e| encode_workspace_error(&e))
    }

    /// Prune orphaned directories under `worktrees_root`, preserving active leases.
    #[pyo3(signature = (options=None))]
    pub fn prune_orphans(
        &self,
        py: Python<'_>,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Vec<String>> {
        let wire_opts: Option<WirePruneOrphansOptions> = match options {
            Some(o) if !o.is_none() => {
                Some(parse_wire(o, "PruneOrphansOptions").map_err(|e| encode_workspace_error(&e))?)
            }
            _ => None,
        };
        let max_age = parse_optional_duration(
            wire_opts.as_ref().and_then(|o| o.max_age_ms),
            "pruneOrphans.maxAgeMs",
        )
        .map_err(|e| encode_workspace_error(&e))?;
        let opts = PruneOrphansOptions {
            include_branches: wire_opts
                .as_ref()
                .and_then(|o| o.include_branches)
                .unwrap_or(false),
            max_age,
        };
        let inner = self.inner.clone();
        let pruned = runtime::block_on(py, async move { inner.prune_orphans(&opts).await })
            .map_err(|e| encode_workspace_error(&e))?;
        Ok(pruned
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect())
    }

    /// Clean up run worktrees (when no leases are active) and optionally remove seed caches.
    #[pyo3(signature = (options=None))]
    pub fn dispose(&self, py: Python<'_>, options: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        let wire_opts: Option<WireDisposeOptions> = match options {
            Some(o) if !o.is_none() => {
                Some(parse_wire(o, "DisposeOptions").map_err(|e| encode_workspace_error(&e))?)
            }
            _ => None,
        };
        let opts = DisposeOptions {
            remove_seeds: wire_opts
                .as_ref()
                .and_then(|o| o.remove_seeds)
                .unwrap_or(false),
        };
        let inner = self.inner.clone();
        runtime::block_on(py, async move { inner.dispose(&opts).await })
            .map_err(|e| encode_workspace_error(&e))
    }
}

/// Register workspace classes on the `_native` module.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyCowFs>()?;
    m.add_class::<PySeedCache>()?;
    m.add_class::<PyGitWorkspace>()?;
    m.add_class::<PyWorkspaceLease>()?;
    Ok(())
}
