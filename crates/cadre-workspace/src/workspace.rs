//! `GitWorkspace` and `WorkspaceLease` lifecycle management across `Detached`, `Branch`,
//! and isolated `Private` checkout modes.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cadre_sandbox::{
    canonicalize_existing, canonicalize_or_normalize, make_tree_removable, path_is_within,
    reject_symlink_escape, remove_tree_force,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::cow::{SeedCache, compute_seed_key};
use crate::error::{Result, WorkspaceError};
use crate::git::{
    GitRunner, path_to_file_url, s_args, validate_author_field, validate_branch_name,
    validate_commit_message, validate_exclude_path, validate_lease_id, verify_worktree_git_entry,
};
use crate::lock::AsyncFileLock;
use crate::types::{
    CheckoutMode, CheckoutModeKind, CheckoutRequest, CommitOptions, CommitResult, PruneOptions,
    PruneResult, ReleaseOptions, SeedConfig, WorkspaceConfig, WorkspaceLeaseInfo,
};

const REPO_LOCK_FILENAME: &str = ".cadre-repo.lock";
const META_DIR_NAME: &str = ".cadre-meta";

/// Persistent metadata written under `<worktrees_dir>/.cadre-meta/` so `prune` can
/// reliably identify CADRE-managed worktrees and private repos without polluting checkouts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseMetadataRecord {
    lease_id: String,
    path: PathBuf,
    mode: CheckoutModeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch_name: Option<String>,
}

/// Stateless entry point for CADRE workspace checkout and pruning operations.
#[derive(Debug, Clone, Copy)]
pub struct GitWorkspace;

impl GitWorkspace {
    /// Checks out an isolated workspace (`Detached`, `Branch`, or `Private`), optionally
    /// hydrating `seed_dirs` from the copy-on-write `SeedCache`.
    pub async fn checkout(config: WorkspaceConfig, req: CheckoutRequest) -> Result<WorkspaceLease> {
        Self::checkout_with_cancel(config, req, None).await
    }

    /// Like [`Self::checkout`], with cooperative cancellation support for lock acquisition
    /// and seed hydration.
    pub async fn checkout_with_cancel(
        config: WorkspaceConfig,
        req: CheckoutRequest,
        cancel: Option<&CancellationToken>,
    ) -> Result<WorkspaceLease> {
        let git = GitRunner::new(config.git_executable.clone());
        let (canon_repo, canon_common_git_dir) = git.verify_repo_root(&config.repo_root).await?;

        let raw_wt_dir = canonicalize_or_normalize(&config.worktrees_dir)?;
        if path_is_within(&raw_wt_dir, &canon_common_git_dir) {
            return Err(WorkspaceError::invalid_config(
                "worktrees_dir cannot reside inside the repository's .git directory",
            ));
        }
        tokio::fs::create_dir_all(&raw_wt_dir)
            .await
            .map_err(|err| {
                WorkspaceError::io(
                    format!("failed to create worktrees_dir {}", raw_wt_dir.display()),
                    &err,
                )
            })?;
        let canon_worktrees_dir = canonicalize_existing(&raw_wt_dir)?;

        let lease_id = match req.lease_id {
            Some(id) => {
                validate_lease_id(&id)?;
                id
            }
            None => Uuid::new_v4().to_string(),
        };

        let target_path = resolve_checkout_target_path(
            &canon_worktrees_dir,
            &canon_repo,
            req.worktree_path.as_deref(),
            &req.mode,
            &lease_id,
        )?;

        let lock_path = canon_worktrees_dir.join(REPO_LOCK_FILENAME);
        let (canon_checkout_path, base_commit, branch_name, resumed_existing) = perform_checkout(
            &git,
            &canon_repo,
            &canon_common_git_dir,
            &canon_worktrees_dir,
            &lock_path,
            &target_path,
            &req.mode,
            &lease_id,
            cancel,
        )
        .await?;

        // Hydrate copy-on-write seed directories if configured and enabled; on failure,
        // clean up freshly created checkouts so failed checkouts never leak directories.
        let seed_res = hydrate_if_configured(
            &canon_checkout_path,
            config.seed.as_ref(),
            req.use_seed,
            resumed_existing,
            cancel,
        )
        .await;
        let (seed_key, seed_hit) = match seed_res {
            Ok(pair) => pair,
            Err(err) => {
                if !resumed_existing {
                    cleanup_failed_checkout(
                        &git,
                        &canon_repo,
                        &canon_worktrees_dir,
                        &canon_checkout_path,
                        req.mode.kind(),
                    )
                    .await;
                }
                return Err(err);
            }
        };

        let git_dir = canon_checkout_path.join(".git");
        let info = WorkspaceLeaseInfo {
            lease_id,
            path: canon_checkout_path,
            mode: req.mode.kind(),
            base_commit,
            branch_name,
            seed_key,
            seed_hit,
            git_dir,
        };

        Ok(WorkspaceLease {
            info,
            repo_root: canon_repo,
            repo_common_git_dir: canon_common_git_dir,
            worktrees_dir: canon_worktrees_dir,
            seed_config: config.seed,
            git,
            released: false,
        })
    }

    /// Prunes orphaned worktrees, private workspaces, and optionally branch worktrees
    /// and cached seed entries while preserving all `opts.active_paths`.
    pub async fn prune(config: &WorkspaceConfig, opts: &PruneOptions) -> Result<PruneResult> {
        Self::prune_with_cancel(config, opts, None).await
    }

    /// Like [`Self::prune`], with cooperative cancellation support.
    pub async fn prune_with_cancel(
        config: &WorkspaceConfig,
        opts: &PruneOptions,
        cancel: Option<&CancellationToken>,
    ) -> Result<PruneResult> {
        let git = GitRunner::new(config.git_executable.clone());
        let (canon_repo, _canon_common) = git.verify_repo_root(&config.repo_root).await?;
        let mut result = PruneResult::default();

        let active_set = canonicalize_active_paths(&opts.active_paths)?;
        let raw_wt_dir = canonicalize_or_normalize(&config.worktrees_dir)?;

        if raw_wt_dir.is_dir() {
            let canon_wt_dir = canonicalize_existing(&raw_wt_dir)?;
            let lock_path = canon_wt_dir.join(REPO_LOCK_FILENAME);
            let _lock = AsyncFileLock::acquire(&lock_path, None, cancel).await?;

            let _ = git
                .run(&canon_repo, &s_args(&["worktree", "prune"]), &[], None)
                .await;

            let registered = git.list_worktrees(&canon_repo).await?;
            let registered_map: HashMap<PathBuf, Option<String>> = registered
                .into_iter()
                .map(|wt| (wt.path, wt.branch))
                .collect();

            let metadata_records = read_all_lease_metadata(&canon_wt_dir);
            let candidates =
                collect_prune_candidates(&canon_wt_dir, &registered_map, &metadata_records)?;

            for (candidate_path, mode) in candidates {
                if !path_is_within(&candidate_path, &canon_wt_dir) || candidate_path == canon_wt_dir
                {
                    continue;
                }
                if is_path_active(&candidate_path, &active_set) {
                    debug!(path = %candidate_path.display(), "preserving active workspace during prune");
                    continue;
                }
                if mode == CheckoutModeKind::Branch && !opts.include_branches {
                    debug!(path = %candidate_path.display(), "preserving branch worktree during prune");
                    continue;
                }

                let exists = fs::symlink_metadata(&candidate_path).is_ok();
                if exists {
                    if registered_map.contains_key(&candidate_path) {
                        remove_linked_worktree(&git, &canon_repo, &candidate_path).await?;
                    } else {
                        remove_tree_force(&candidate_path).map_err(|err| {
                            WorkspaceError::io(
                                format!("failed to remove workspace {}", candidate_path.display()),
                                &err,
                            )
                        })?;
                    }
                    result.removed_paths.push(candidate_path.clone());
                }
                remove_lease_metadata(&canon_wt_dir, &candidate_path);
            }

            let _ = git
                .run(&canon_repo, &s_args(&["worktree", "prune"]), &[], None)
                .await;
        }

        if opts.remove_seeds
            && let Some(seed_cfg) = &config.seed
        {
            let cache = SeedCache::new(seed_cfg.clone());
            result.removed_seeds = cache.prune_all(cancel).await?;
        }

        result.removed_paths.sort();
        result.removed_seeds.sort();
        Ok(result)
    }
}

/// Active lease handle for a checked-out workspace.
///
/// Prefer calling [`Self::release`] explicitly to surface teardown errors and optionally
/// promote seed caches. Dropping without `release()` triggers a safe, non-panicking
/// fallback cleanup for `Detached` and `Private` checkouts while leaving `Branch`
/// worktrees resumable on disk.
#[derive(Debug)]
pub struct WorkspaceLease {
    info: WorkspaceLeaseInfo,
    repo_root: PathBuf,
    repo_common_git_dir: PathBuf,
    worktrees_dir: PathBuf,
    seed_config: Option<SeedConfig>,
    git: GitRunner,
    released: bool,
}

impl WorkspaceLease {
    /// Returns serializable metadata about this lease.
    pub fn info(&self) -> &WorkspaceLeaseInfo {
        &self.info
    }

    /// Returns the canonical filesystem root of this checked-out workspace.
    pub fn path(&self) -> &Path {
        &self.info.path
    }

    /// Validates `.git` integrity, stages changes respecting `opts.exclude_paths`, and
    /// commits them inside the workspace.
    pub async fn commit(&self, opts: &CommitOptions) -> Result<CommitResult> {
        validate_commit_message(&opts.message)?;
        if let Some(name) = &opts.author_name {
            validate_author_field(name, "author_name")?;
        }
        if let Some(email) = &opts.author_email {
            validate_author_field(email, "author_email")?;
        }
        let mut excludes = Vec::with_capacity(opts.exclude_paths.len());
        for raw in &opts.exclude_paths {
            excludes.push(validate_exclude_path(raw)?);
        }

        // Verify .git integrity before invoking mutating git commands.
        self.verify_git_integrity().await?;

        // Reset index to HEAD first so any pre-staged excluded files are cleared cleanly.
        self.git
            .run_ok(
                &self.info.path,
                &s_args(&["reset", "-q", "HEAD"]),
                &[],
                None,
            )
            .await?;

        let mut add_args = s_args(&["add", "-A", "--", "."]);
        for ex in &excludes {
            add_args.push(format!(":(top,literal,exclude){ex}"));
        }
        self.git
            .run_ok(&self.info.path, &add_args, &[], None)
            .await?;

        let diff_out = self
            .git
            .run(
                &self.info.path,
                &s_args(&["diff", "--cached", "--name-only", "-z"]),
                &[],
                None,
            )
            .await?;
        if diff_out.exit_code != Some(0) {
            return Err(WorkspaceError::git_failed(format!(
                "git diff --cached failed: {}",
                diff_out.stderr.trim()
            )));
        }

        let files_changed = diff_out
            .stdout
            .split('\0')
            .filter(|s| !s.is_empty())
            .count() as u64;

        if files_changed == 0 && !opts.allow_empty {
            let head_sha = self.git.rev_parse_commit(&self.info.path, "HEAD").await?;
            return Ok(CommitResult {
                commit_sha: head_sha,
                files_changed: 0,
                empty: true,
            });
        }

        let mut commit_args = s_args(&["-c", "commit.gpgsign=false", "commit", "-F", "-"]);
        if opts.allow_empty {
            commit_args.push("--allow-empty".to_string());
        }

        let mut extra_env: Vec<(&str, &str)> = Vec::new();
        if let Some(name) = opts.author_name.as_deref() {
            extra_env.push(("GIT_AUTHOR_NAME", name));
            extra_env.push(("GIT_COMMITTER_NAME", name));
        }
        if let Some(email) = opts.author_email.as_deref() {
            extra_env.push(("GIT_AUTHOR_EMAIL", email));
            extra_env.push(("GIT_COMMITTER_EMAIL", email));
        }

        self.git
            .run_ok(
                &self.info.path,
                &commit_args,
                &extra_env,
                Some(opts.message.as_bytes()),
            )
            .await?;

        let commit_sha = self.git.rev_parse_commit(&self.info.path, "HEAD").await?;
        Ok(CommitResult {
            commit_sha,
            files_changed,
            empty: files_changed == 0,
        })
    }

    /// Releases this workspace lease, validating `.git` integrity, optionally promoting
    /// hydrated `seed_dirs` into the copy-on-write `SeedCache`, and cleaning up according
    /// to mode and `opts`.
    pub async fn release(mut self, opts: ReleaseOptions) -> Result<()> {
        // Mark released immediately on any tamper failure so `Drop` will not silently
        // delete or traverse a tampered workspace.
        if let Err(err) = self.verify_git_integrity().await {
            self.released = true;
            return Err(err);
        }

        if opts.promote_seed
            && !self.info.seed_hit
            && let Some(seed_cfg) = &self.seed_config
        {
            // Recompute key against current lockfiles so mutated lockfiles never poison
            // an older cache entry.
            if let Some(seed_key) = compute_seed_key(&self.info.path, seed_cfg)? {
                let cache = SeedCache::new(seed_cfg.clone());
                let _ = cache.promote(&self.info.path, &seed_key, None).await?;
            }
        }

        let lock_path = self.worktrees_dir.join(REPO_LOCK_FILENAME);
        match self.info.mode {
            CheckoutModeKind::Detached => {
                let _lock = AsyncFileLock::acquire(&lock_path, None, None).await?;
                remove_linked_worktree(&self.git, &self.repo_root, &self.info.path).await?;
                remove_lease_metadata(&self.worktrees_dir, &self.info.path);
            }
            CheckoutModeKind::Branch => {
                if opts.remove_branch_worktree {
                    let _lock = AsyncFileLock::acquire(&lock_path, None, None).await?;
                    remove_linked_worktree(&self.git, &self.repo_root, &self.info.path).await?;
                    remove_lease_metadata(&self.worktrees_dir, &self.info.path);
                }
            }
            CheckoutModeKind::Private => {
                remove_tree_force(&self.info.path).map_err(|err| {
                    WorkspaceError::io(
                        format!(
                            "failed to remove private workspace {}",
                            self.info.path.display()
                        ),
                        &err,
                    )
                })?;
                remove_lease_metadata(&self.worktrees_dir, &self.info.path);
            }
        }

        self.released = true;
        Ok(())
    }

    async fn verify_git_integrity(&self) -> Result<()> {
        match self.info.mode {
            CheckoutModeKind::Private => self.git.verify_private_git_dir(&self.info.path).await,
            CheckoutModeKind::Detached | CheckoutModeKind::Branch => {
                verify_worktree_git_entry(&self.info.path, &self.repo_common_git_dir)
            }
        }
    }
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        warn!(
            lease_id = %self.info.lease_id,
            path = %self.info.path.display(),
            mode = ?self.info.mode,
            "WorkspaceLease dropped without explicit release()"
        );

        // Preserve persistent Branch worktrees by default; safely remove Detached/Private dirs.
        if matches!(
            self.info.mode,
            CheckoutModeKind::Detached | CheckoutModeKind::Private
        ) && path_is_within(&self.info.path, &self.worktrees_dir)
            && self.info.path != self.worktrees_dir
        {
            if let Ok(meta) = fs::symlink_metadata(&self.info.path)
                && !meta.file_type().is_symlink()
            {
                let _ = remove_tree_force(&self.info.path);
            }
            remove_lease_metadata(&self.worktrees_dir, &self.info.path);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn perform_checkout(
    git: &GitRunner,
    canon_repo: &Path,
    canon_common_git_dir: &Path,
    canon_worktrees_dir: &Path,
    lock_path: &Path,
    target_path: &Path,
    mode: &CheckoutMode,
    lease_id: &str,
    cancel: Option<&CancellationToken>,
) -> Result<(PathBuf, String, Option<String>, bool)> {
    match mode {
        CheckoutMode::Detached { base_ref } => {
            let _lock = AsyncFileLock::acquire(lock_path, None, cancel).await?;
            let (path, sha) = checkout_detached(
                git,
                canon_repo,
                target_path,
                base_ref.as_deref().unwrap_or("HEAD"),
            )
            .await?;
            write_lease_metadata(
                canon_worktrees_dir,
                &LeaseMetadataRecord {
                    lease_id: lease_id.to_string(),
                    path: path.clone(),
                    mode: CheckoutModeKind::Detached,
                    branch_name: None,
                },
            )?;
            Ok((path, sha, None, false))
        }
        CheckoutMode::Branch {
            branch_name,
            base_ref,
            resume,
        } => {
            validate_branch_name(branch_name)?;
            let _lock = AsyncFileLock::acquire(lock_path, None, cancel).await?;
            let (path, sha, reused) = checkout_branch(
                git,
                canon_repo,
                canon_common_git_dir,
                target_path,
                branch_name,
                base_ref.as_deref(),
                *resume,
            )
            .await?;
            write_lease_metadata(
                canon_worktrees_dir,
                &LeaseMetadataRecord {
                    lease_id: lease_id.to_string(),
                    path: path.clone(),
                    mode: CheckoutModeKind::Branch,
                    branch_name: Some(branch_name.clone()),
                },
            )?;
            Ok((path, sha, Some(branch_name.clone()), reused))
        }
        CheckoutMode::Private { commit_ref } => {
            let base_commit = {
                let _lock = AsyncFileLock::acquire(lock_path, None, cancel).await?;
                git.rev_parse_commit(canon_repo, commit_ref.as_deref().unwrap_or("HEAD"))
                    .await?
            };
            let path = checkout_private(git, canon_repo, target_path, &base_commit).await?;
            write_lease_metadata(
                canon_worktrees_dir,
                &LeaseMetadataRecord {
                    lease_id: lease_id.to_string(),
                    path: path.clone(),
                    mode: CheckoutModeKind::Private,
                    branch_name: None,
                },
            )?;
            Ok((path, base_commit, None, false))
        }
    }
}

async fn hydrate_if_configured(
    checkout_path: &Path,
    seed_cfg: Option<&SeedConfig>,
    use_seed: bool,
    only_missing: bool,
    cancel: Option<&CancellationToken>,
) -> Result<(Option<String>, bool)> {
    if !use_seed {
        return Ok((None, false));
    }
    let Some(cfg) = seed_cfg else {
        return Ok((None, false));
    };
    let cache = SeedCache::new(cfg.clone());
    let key = cache.compute_key(checkout_path)?;
    if let Some(ref k) = key {
        let res = cache
            .hydrate(checkout_path, k, only_missing, cancel)
            .await?;
        Ok((key, res.hit))
    } else {
        Ok((None, false))
    }
}

async fn cleanup_failed_checkout(
    git: &GitRunner,
    repo_root: &Path,
    worktrees_dir: &Path,
    checkout_path: &Path,
    mode: CheckoutModeKind,
) {
    match mode {
        CheckoutModeKind::Private => {
            let _ = remove_tree_force(checkout_path);
        }
        CheckoutModeKind::Detached | CheckoutModeKind::Branch => {
            let lock_path = worktrees_dir.join(REPO_LOCK_FILENAME);
            if let Ok(_lock) = AsyncFileLock::acquire(&lock_path, None, None).await {
                let _ = remove_linked_worktree(git, repo_root, checkout_path).await;
            } else {
                let _ = remove_tree_force(checkout_path);
            }
        }
    }
    remove_lease_metadata(worktrees_dir, checkout_path);
}

async fn checkout_detached(
    git: &GitRunner,
    repo_root: &Path,
    target_path: &Path,
    base_ref: &str,
) -> Result<(PathBuf, String)> {
    if fs::symlink_metadata(target_path).is_ok() {
        return Err(WorkspaceError::already_exists(format!(
            "detached worktree path already exists: {}",
            target_path.display()
        )));
    }
    let base_commit = git.rev_parse_commit(repo_root, base_ref).await?;
    ensure_parent_dir(target_path)?;

    let target_str = target_path.to_string_lossy().into_owned();
    git.run_ok(
        repo_root,
        &s_args(&[
            "worktree",
            "add",
            "--detach",
            "--",
            &target_str,
            &base_commit,
        ]),
        &[],
        None,
    )
    .await?;

    let canon_path = canonicalize_existing(target_path)?;
    Ok((canon_path, base_commit))
}

async fn checkout_branch(
    git: &GitRunner,
    repo_root: &Path,
    repo_common_git_dir: &Path,
    target_path: &Path,
    branch_name: &str,
    base_ref: Option<&str>,
    resume: bool,
) -> Result<(PathBuf, String, bool)> {
    let branch_exists = git.branch_exists(repo_root, branch_name).await?;
    let path_exists = fs::symlink_metadata(target_path).is_ok();

    if resume && path_exists {
        let canon_path = canonicalize_existing(target_path)?;
        verify_worktree_git_entry(&canon_path, repo_common_git_dir)?;
        let active_branch = git
            .run_ok(
                &canon_path,
                &s_args(&["symbolic-ref", "--short", "HEAD"]),
                &[],
                None,
            )
            .await
            .map_err(|_| {
                WorkspaceError::invalid_config(format!(
                    "cannot resume {}: worktree is not on branch '{branch_name}'",
                    canon_path.display()
                ))
            })?;
        if active_branch != branch_name {
            return Err(WorkspaceError::invalid_config(format!(
                "cannot resume {}: expected branch '{branch_name}', found '{active_branch}'",
                canon_path.display()
            )));
        }
        let head_sha = git.rev_parse_commit(&canon_path, "HEAD").await?;
        return Ok((canon_path, head_sha, true));
    }

    if path_exists {
        return Err(WorkspaceError::already_exists(format!(
            "branch worktree path already exists (set resume: true to reuse): {}",
            target_path.display()
        )));
    }

    if branch_exists {
        if !resume {
            return Err(WorkspaceError::already_exists(format!(
                "branch '{branch_name}' already exists (set resume: true to reuse)"
            )));
        }

        // Clear any stale administrative worktree references before attaching existing branch.
        let _ = git
            .run(repo_root, &s_args(&["worktree", "prune"]), &[], None)
            .await;

        ensure_parent_dir(target_path)?;
        let target_str = target_path.to_string_lossy().into_owned();
        git.run_ok(
            repo_root,
            &s_args(&["worktree", "add", "--", &target_str, branch_name]),
            &[],
            None,
        )
        .await?;

        let canon_path = canonicalize_existing(target_path)?;
        let head_sha = git.rev_parse_commit(&canon_path, "HEAD").await?;
        return Ok((canon_path, head_sha, false));
    }

    let base_commit = git
        .rev_parse_commit(repo_root, base_ref.unwrap_or("HEAD"))
        .await?;
    ensure_parent_dir(target_path)?;
    let target_str = target_path.to_string_lossy().into_owned();
    git.run_ok(
        repo_root,
        &s_args(&[
            "worktree",
            "add",
            "-b",
            branch_name,
            "--",
            &target_str,
            &base_commit,
        ]),
        &[],
        None,
    )
    .await?;

    let canon_path = canonicalize_existing(target_path)?;
    Ok((canon_path, base_commit, false))
}

async fn checkout_private(
    git: &GitRunner,
    repo_root: &Path,
    target_path: &Path,
    base_commit: &str,
) -> Result<PathBuf> {
    if fs::symlink_metadata(target_path).is_ok() {
        return Err(WorkspaceError::already_exists(format!(
            "private workspace path already exists: {}",
            target_path.display()
        )));
    }
    fs::create_dir_all(target_path).map_err(|err| {
        WorkspaceError::io(
            format!(
                "failed to create private workspace {}",
                target_path.display()
            ),
            &err,
        )
    })?;

    let setup_result: Result<PathBuf> = async {
        let canon_target = canonicalize_existing(target_path)?;
        git.run_ok(&canon_target, &s_args(&["init", "--quiet"]), &[], None)
            .await?;

        let source_url = path_to_file_url(repo_root)?;
        // Fetch strictly the single target commit with depth=1 and no tags/remotes,
        // enabling `uploadpack.allowAnySHA1InWant` in the local upload-pack subprocess
        // so non-tip commits can be exported cleanly without shell interpolation.
        git.run_ok(
            &canon_target,
            &s_args(&[
                "-c",
                "protocol.file.allow=always",
                "fetch",
                "--quiet",
                "--no-tags",
                "--depth=1",
                "--",
                &source_url,
                base_commit,
            ]),
            &[
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "uploadpack.allowAnySHA1InWant"),
                ("GIT_CONFIG_VALUE_0", "true"),
            ],
            None,
        )
        .await?;

        git.run_ok(
            &canon_target,
            &s_args(&["checkout", "--quiet", "--detach", base_commit]),
            &[],
            None,
        )
        .await?;

        // Remove FETCH_HEAD so no transient fetch pointer remains in `.git`.
        let fetch_head = canon_target.join(".git/FETCH_HEAD");
        if fetch_head.exists() {
            let _ = fs::remove_file(&fetch_head);
        }

        // Verify isolation invariants immediately after creation.
        git.verify_private_git_dir(&canon_target).await?;
        Ok(canon_target)
    }
    .await;

    if setup_result.is_err() {
        let _ = remove_tree_force(target_path);
    }
    setup_result
}

async fn remove_linked_worktree(git: &GitRunner, repo_root: &Path, wt_path: &Path) -> Result<()> {
    let _ = make_tree_removable(wt_path);
    let wt_str = wt_path.to_string_lossy().into_owned();
    let rm_res = git
        .run(
            repo_root,
            &s_args(&["worktree", "remove", "--force", "--", &wt_str]),
            &[],
            None,
        )
        .await;

    if fs::symlink_metadata(wt_path).is_ok() {
        remove_tree_force(wt_path).map_err(|err| {
            WorkspaceError::io(
                format!("failed to force-remove worktree {}", wt_path.display()),
                &err,
            )
        })?;
    }

    if rm_res.is_err() || rm_res.is_ok_and(|o| o.exit_code != Some(0)) {
        let _ = git
            .run(repo_root, &s_args(&["worktree", "prune"]), &[], None)
            .await;
    }

    Ok(())
}

fn resolve_checkout_target_path(
    canon_worktrees_dir: &Path,
    canon_repo: &Path,
    explicit: Option<&Path>,
    mode: &CheckoutMode,
    lease_id: &str,
) -> Result<PathBuf> {
    let candidate = match explicit {
        Some(raw) => {
            if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                canon_worktrees_dir.join(raw)
            }
        }
        None => canon_worktrees_dir.join(default_checkout_dir_name(mode, lease_id)),
    };

    let resolved = reject_symlink_escape(canon_worktrees_dir, &candidate)?;
    if resolved == canon_worktrees_dir {
        return Err(WorkspaceError::policy_violation(
            "worktree_path must be a subdirectory inside worktrees_dir, not worktrees_dir itself",
        ));
    }

    let meta_dir = canon_worktrees_dir.join(META_DIR_NAME);
    let lock_file = canon_worktrees_dir.join(REPO_LOCK_FILENAME);
    if path_is_within(&resolved, &meta_dir) || resolved == lock_file {
        return Err(WorkspaceError::policy_violation(format!(
            "worktree_path targets reserved CADRE metadata path: {}",
            resolved.display()
        )));
    }
    if resolved == canon_repo || path_is_within(canon_repo, &resolved) {
        return Err(WorkspaceError::policy_violation(
            "worktree_path cannot equal or enclose repo_root",
        ));
    }

    Ok(resolved)
}

fn default_checkout_dir_name(mode: &CheckoutMode, lease_id: &str) -> String {
    match mode {
        CheckoutMode::Detached { .. } => format!("detached-{lease_id}"),
        CheckoutMode::Branch { branch_name, .. } => {
            let slug = sanitize_slug(branch_name, 32);
            let digest = short_sha256(branch_name.as_bytes(), 12);
            if slug.is_empty() {
                format!("branch-{digest}")
            } else {
                format!("branch-{slug}-{digest}")
            }
        }
        CheckoutMode::Private { .. } => format!("private-{lease_id}"),
    }
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            WorkspaceError::io(
                format!("failed to create parent directory {}", parent.display()),
                &err,
            )
        })?;
    }
    Ok(())
}

fn meta_record_path(worktrees_dir: &Path, checkout_path: &Path) -> PathBuf {
    let key = short_sha256(checkout_path.to_string_lossy().as_bytes(), 24);
    worktrees_dir
        .join(META_DIR_NAME)
        .join(format!("{key}.json"))
}

fn write_lease_metadata(worktrees_dir: &Path, record: &LeaseMetadataRecord) -> Result<()> {
    let meta_dir = worktrees_dir.join(META_DIR_NAME);
    fs::create_dir_all(&meta_dir).map_err(|err| {
        WorkspaceError::io(
            format!("failed to create metadata dir {}", meta_dir.display()),
            &err,
        )
    })?;

    let final_path = meta_record_path(worktrees_dir, &record.path);
    let tmp_path = meta_dir.join(format!(".tmp-{}.json", Uuid::new_v4()));
    let bytes = serde_json::to_vec_pretty(record).map_err(|err| {
        WorkspaceError::invalid_config(format!("failed to serialize meta: {err}"))
    })?;
    fs::write(&tmp_path, bytes).map_err(|err| {
        WorkspaceError::io(
            format!("failed to write metadata temp {}", tmp_path.display()),
            &err,
        )
    })?;
    fs::rename(&tmp_path, &final_path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        WorkspaceError::io(
            format!("failed to publish metadata {}", final_path.display()),
            &err,
        )
    })
}

fn remove_lease_metadata(worktrees_dir: &Path, checkout_path: &Path) {
    let path = meta_record_path(worktrees_dir, checkout_path);
    let _ = fs::remove_file(path);
}

fn read_all_lease_metadata(worktrees_dir: &Path) -> HashMap<PathBuf, LeaseMetadataRecord> {
    let mut map = HashMap::new();
    let meta_dir = worktrees_dir.join(META_DIR_NAME);
    let Ok(entries) = fs::read_dir(&meta_dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(record) = serde_json::from_slice::<LeaseMetadataRecord>(&bytes)
        {
            let norm =
                canonicalize_or_normalize(&record.path).unwrap_or_else(|_| record.path.clone());
            map.insert(norm, record);
        }
    }
    map
}

fn collect_prune_candidates(
    canon_wt_dir: &Path,
    registered_map: &HashMap<PathBuf, Option<String>>,
    metadata_records: &HashMap<PathBuf, LeaseMetadataRecord>,
) -> Result<Vec<(PathBuf, CheckoutModeKind)>> {
    let mut candidates: HashMap<PathBuf, CheckoutModeKind> = HashMap::new();

    // 1. Metadata-tracked checkouts (covers custom nested worktree_path values too).
    for (path, rec) in metadata_records {
        let mode = match registered_map.get(path) {
            Some(Some(_)) => CheckoutModeKind::Branch,
            Some(None) => CheckoutModeKind::Detached,
            None => rec.mode,
        };
        candidates.insert(path.clone(), mode);
    }

    // 2. Registered git worktrees living under worktrees_dir.
    for (path, branch) in registered_map {
        if path_is_within(path, canon_wt_dir) && path != canon_wt_dir {
            let mode = if branch.is_some() {
                CheckoutModeKind::Branch
            } else {
                CheckoutModeKind::Detached
            };
            candidates.insert(path.clone(), mode);
        }
    }

    // 3. Direct children matching CADRE default naming prefixes (orphans without metadata).
    let entries = match fs::read_dir(canon_wt_dir) {
        Ok(e) => e,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(WorkspaceError::io(
                format!("failed to read worktrees_dir {}", canon_wt_dir.display()),
                &err,
            ));
        }
    };
    for entry in entries {
        let entry =
            entry.map_err(|err| WorkspaceError::io("failed to read worktrees_dir entry", &err))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == META_DIR_NAME || name_str == REPO_LOCK_FILENAME {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let canon_entry = canonicalize_existing(&path)?;
        if candidates.contains_key(&canon_entry) {
            continue;
        }
        if name_str.starts_with("detached-") {
            candidates.insert(canon_entry, CheckoutModeKind::Detached);
        } else if name_str.starts_with("private-") {
            candidates.insert(canon_entry, CheckoutModeKind::Private);
        } else if name_str.starts_with("branch-") {
            candidates.insert(canon_entry, CheckoutModeKind::Branch);
        }
    }

    let mut list: Vec<(PathBuf, CheckoutModeKind)> = candidates.into_iter().collect();
    list.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(list)
}

fn canonicalize_active_paths(paths: &[PathBuf]) -> Result<HashSet<PathBuf>> {
    let mut set = HashSet::with_capacity(paths.len());
    for p in paths {
        set.insert(canonicalize_or_normalize(p)?);
    }
    Ok(set)
}

fn is_path_active(candidate: &Path, active_set: &HashSet<PathBuf>) -> bool {
    active_set.iter().any(|active| {
        active == candidate
            || path_is_within(active, candidate)
            || path_is_within(candidate, active)
    })
}

fn sanitize_slug(input: &str, max_len: usize) -> String {
    let raw: String = input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(max_len)
        .collect();
    raw.trim_matches('-').to_string()
}

fn short_sha256(bytes: &[u8], hex_len: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(hex_len);
    for &b in &digest {
        if out.len() < hex_len {
            out.push(HEX[(b >> 4) as usize] as char);
        }
        if out.len() < hex_len {
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        if out.len() >= hex_len {
            break;
        }
    }
    out
}
