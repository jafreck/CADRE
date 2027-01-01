use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const fn default_true() -> bool {
    true
}

/// Configuration for the internal copy-on-write `SeedCache`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SeedConfig {
    /// Directory where cached seed entries and staging trees are stored.
    pub cache_dir: PathBuf,
    /// Relative paths (within the workspace) to lockfiles hashed to derive `seed_key`.
    #[serde(default)]
    pub lockfiles: Vec<String>,
    /// Relative paths (within the workspace) to dependency/build directories to seed and promote.
    #[serde(default)]
    pub seed_dirs: Vec<String>,
    /// Optional prefix folded into `seed_key` (e.g., toolchain or platform tag).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_prefix: Option<String>,
}

/// Top-level immutable configuration for `GitWorkspace` operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceConfig {
    /// Path to the backing Git repository.
    pub repo_root: PathBuf,
    /// Base directory under which worktrees and private checkouts are created.
    pub worktrees_dir: PathBuf,
    /// Optional copy-on-write seed cache configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<SeedConfig>,
    /// Optional explicit path to the `git` executable (defaults to searching `PATH`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_executable: Option<PathBuf>,
}

/// Checkout mode requested for `GitWorkspace::checkout`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CheckoutMode {
    /// Disposable detached `git worktree` at `base_ref` (defaults to `HEAD`).
    Detached {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_ref: Option<String>,
    },
    /// Persistent branch-backed `git worktree`.
    Branch {
        /// Branch name to create or resume.
        branch_name: String,
        /// Optional starting commit/ref when creating the branch (defaults to `HEAD`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_ref: Option<String>,
        /// When `true`, reuse an existing branch/worktree cleanly instead of failing.
        #[serde(default)]
        resume: bool,
    },
    /// Isolated single-commit private Git repository with no shared refs, alternates,
    /// remotes, or shared common gitdir.
    Private {
        /// Commit/ref to export into the isolated repository (defaults to `HEAD`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_ref: Option<String>,
    },
}

impl Default for CheckoutMode {
    fn default() -> Self {
        Self::Detached { base_ref: None }
    }
}

impl CheckoutMode {
    /// Returns the flat discriminant kind for this checkout mode.
    pub const fn kind(&self) -> CheckoutModeKind {
        match self {
            Self::Detached { .. } => CheckoutModeKind::Detached,
            Self::Branch { .. } => CheckoutModeKind::Branch,
            Self::Private { .. } => CheckoutModeKind::Private,
        }
    }
}

/// Flat checkout mode kind returned in `WorkspaceLeaseInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum CheckoutModeKind {
    Detached,
    Branch,
    Private,
}

/// Request parameters for `GitWorkspace::checkout`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutRequest {
    /// Checkout isolation mode (`detached`, `branch`, or `private`).
    #[serde(default)]
    pub mode: CheckoutMode,
    /// Optional explicit checkout directory (must resolve strictly inside `worktrees_dir`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    /// Whether to hydrate `seed_dirs` from `WorkspaceConfig::seed` (defaults to `true`
    /// when `config.seed` is configured).
    #[serde(default = "default_true")]
    pub use_seed: bool,
    /// Optional caller-supplied lease identifier (used for default directory naming).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
}

impl CheckoutRequest {
    /// Creates a `Detached` checkout request at `base_ref` (or `HEAD` when `None`).
    pub fn detached(base_ref: Option<String>) -> Self {
        Self {
            mode: CheckoutMode::Detached { base_ref },
            worktree_path: None,
            use_seed: true,
            lease_id: None,
        }
    }

    /// Creates a `Branch` checkout request.
    pub fn branch(branch_name: impl Into<String>, base_ref: Option<String>, resume: bool) -> Self {
        Self {
            mode: CheckoutMode::Branch {
                branch_name: branch_name.into(),
                base_ref,
                resume,
            },
            worktree_path: None,
            use_seed: true,
            lease_id: None,
        }
    }

    /// Creates an isolated single-commit `Private` checkout request.
    pub fn private(commit_ref: Option<String>) -> Self {
        Self {
            mode: CheckoutMode::Private { commit_ref },
            worktree_path: None,
            use_seed: true,
            lease_id: None,
        }
    }
}

/// Serializable metadata describing an active `WorkspaceLease`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceLeaseInfo {
    /// Unique identifier for this lease.
    pub lease_id: String,
    /// Canonical filesystem path of the checked-out workspace.
    pub path: PathBuf,
    /// Isolation mode used to create this workspace.
    pub mode: CheckoutModeKind,
    /// Verified full commit SHA checked out at creation/resume time.
    pub base_commit: String,
    /// Active branch name for `Branch` mode (`None` for `Detached` and `Private`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    /// Deterministic SHA-256 seed cache key computed from configured lockfiles, if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_key: Option<String>,
    /// Whether `seed_dirs` were hydrated from an existing `SeedCache` entry.
    pub seed_hit: bool,
    /// Path to the workspace's `.git` pointer file (`Detached`/`Branch`) or isolated `.git`
    /// directory (`Private`). Callers should pass this to `cadre-sandbox`'s
    /// `FsPolicy::deny_write_roots` to protect Git metadata from confined processes.
    pub git_dir: PathBuf,
}

/// Options for `WorkspaceLease::commit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitOptions {
    /// Commit message (must be non-empty and contain no NUL bytes).
    pub message: String,
    /// Relative paths within the workspace to exclude from staging and commit.
    #[serde(default)]
    pub exclude_paths: Vec<String>,
    /// Optional commit author/committer name override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_name: Option<String>,
    /// Optional commit author/committer email override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_email: Option<String>,
    /// When `true`, creates a new empty commit even when no files changed.
    /// When `false` (default) and no files changed, returns `CommitResult` with
    /// `empty: true`, `files_changed: 0`, and the unchanged `HEAD` commit SHA.
    #[serde(default)]
    pub allow_empty: bool,
}

impl CommitOptions {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exclude_paths: Vec::new(),
            author_name: None,
            author_email: None,
            allow_empty: false,
        }
    }
}

/// Outcome of `WorkspaceLease::commit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitResult {
    /// Resulting `HEAD` commit SHA (new commit SHA if created, or existing `HEAD` if
    /// `empty` is `true` and `allow_empty` was `false`).
    pub commit_sha: String,
    /// Number of changed files included in the commit.
    pub files_changed: u64,
    /// `true` when there were zero staged file changes.
    pub empty: bool,
}

/// Options for `WorkspaceLease::release`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseOptions {
    /// When `true` and `WorkspaceConfig::seed` is configured, atomically promote the
    /// workspace's `seed_dirs` into the copy-on-write `SeedCache` before tearing down the workspace.
    #[serde(default)]
    pub promote_seed: bool,
    /// Whether to remove the worktree directory for `Branch` mode.
    /// Defaults to `false` so branch worktrees stay resumable; `Detached` and `Private`
    /// workspaces are always removed on release.
    #[serde(default)]
    pub remove_branch_worktree: bool,
}

/// Options for `GitWorkspace::prune`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PruneOptions {
    /// Also remove persistent `Branch` worktrees (defaults to `false`).
    #[serde(default)]
    pub include_branches: bool,
    /// Also clear cached seed entries under `config.seed.cache_dir` (defaults to `false`).
    #[serde(default)]
    pub remove_seeds: bool,
    /// Active workspace paths that must be preserved.
    #[serde(default)]
    pub active_paths: Vec<PathBuf>,
}

/// Summary of directories removed by `GitWorkspace::prune`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PruneResult {
    /// Removed worktree and private workspace directories.
    pub removed_paths: Vec<PathBuf>,
    /// Removed seed cache entry directories.
    pub removed_seeds: Vec<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use schemars::schema_for;

    #[test]
    fn wire_json_matches_camel_case_contract() {
        let req = CheckoutRequest::branch("feat/test", Some("main".to_string()), true);
        let val = serde_json::to_value(&req).unwrap();
        assert_eq!(val["mode"]["type"], "branch");
        assert_eq!(val["mode"]["branchName"], "feat/test");
        assert_eq!(val["mode"]["baseRef"], "main");
        assert_eq!(val["mode"]["resume"], true);
        assert_eq!(val["useSeed"], true);

        let detached: CheckoutRequest = serde_json::from_value(serde_json::json!({
            "mode": { "type": "detached" }
        }))
        .unwrap();
        assert_eq!(detached.mode, CheckoutMode::Detached { base_ref: None });
        assert!(detached.use_seed);

        let private = CheckoutRequest::private(Some("HEAD".to_string()));
        let pval = serde_json::to_value(&private).unwrap();
        assert_eq!(pval["mode"]["type"], "private");
        assert_eq!(pval["mode"]["commitRef"], "HEAD");

        let info = WorkspaceLeaseInfo {
            lease_id: "ls-1".to_string(),
            path: PathBuf::from("/tmp/wt"),
            mode: CheckoutModeKind::Private,
            base_commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
            branch_name: None,
            seed_key: Some("abc".to_string()),
            seed_hit: true,
            git_dir: PathBuf::from("/tmp/wt/.git"),
        };
        let ival = serde_json::to_value(&info).unwrap();
        assert_eq!(ival["leaseId"], "ls-1");
        assert_eq!(ival["mode"], "private");
        assert_eq!(
            ival["baseCommit"],
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(ival["seedHit"], true);
        assert_eq!(ival["gitDir"], "/tmp/wt/.git");
        assert!(ival.get("branchName").is_none());
    }

    #[test]
    fn json_schemas_generate_cleanly() {
        let s1 = serde_json::to_value(schema_for!(WorkspaceConfig)).unwrap();
        assert!(s1["properties"]["repoRoot"].is_object());
        assert!(s1["properties"]["worktreesDir"].is_object());

        let s2 = serde_json::to_value(schema_for!(CheckoutRequest)).unwrap();
        assert!(s2["properties"]["worktreePath"].is_object());
        assert!(s2["properties"]["useSeed"].is_object());

        let s3 = serde_json::to_value(schema_for!(WorkspaceLeaseInfo)).unwrap();
        assert!(s3["properties"]["baseCommit"].is_object());
        assert!(s3["properties"]["gitDir"].is_object());

        let s4 = serde_json::to_value(schema_for!(CommitOptions)).unwrap();
        assert!(s4["properties"]["excludePaths"].is_object());
        assert!(s4["properties"]["allowEmpty"].is_object());

        let s5 = serde_json::to_value(schema_for!(CommitResult)).unwrap();
        assert!(s5["properties"]["commitSha"].is_object());
        assert!(s5["properties"]["filesChanged"].is_object());

        let s6 = serde_json::to_value(schema_for!(ReleaseOptions)).unwrap();
        assert!(s6["properties"]["promoteSeed"].is_object());
        assert!(s6["properties"]["removeBranchWorktree"].is_object());

        let s7 = serde_json::to_value(schema_for!(PruneOptions)).unwrap();
        assert!(s7["properties"]["includeBranches"].is_object());
        assert!(s7["properties"]["activePaths"].is_object());

        let s8 = serde_json::to_value(schema_for!(PruneResult)).unwrap();
        assert!(s8["properties"]["removedPaths"].is_object());
        assert!(s8["properties"]["removedSeeds"].is_object());
    }
}
