//! Comprehensive integration tests for `cadre-workspace` (`GitWorkspace`, `WorkspaceLease`,
//! `SeedCache`, `.git` tamper verification, `Drop` cleanup, `prune_orphans`, flag-injection
//! defense, and true multi-process concurrency).

use std::collections::BTreeMap;
use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use cadre_workspace::{
    CancellationToken, CheckoutMode, CheckoutStrategy, CommitAuthor, DisposeOptions, GitClient,
    GitWorkspace, GitWorkspaceConfig, PruneOrphansOptions, SeedPromoteOptions, SeedSpec,
    canonical_path, make_tree_removable,
};

fn make_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    canonical_path(&dir)
}

fn cleanup_dir(dir: &Path) {
    make_tree_removable(dir);
    let _ = fs::remove_dir_all(dir);
}

async fn init_repo(dir: &Path) -> String {
    fs::create_dir_all(dir).unwrap();
    let git = GitClient::new();
    git.run_in_cwd(dir, &["init", "-b", "main"], &BTreeMap::new())
        .await
        .unwrap();
    fs::write(dir.join("README.md"), b"hello\n").unwrap();
    git.add_all(dir).await.unwrap();
    git.commit(
        dir,
        "init",
        &CommitAuthor {
            name: "Test".to_owned(),
            email: "test@local".to_owned(),
        },
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn detached_leases_hydrate_build_seeds_support_concurrency_and_dispose_cleanly() {
    let root = make_temp_dir("cadre-ws-detached");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let workspace =
        GitWorkspace::new(GitWorkspaceConfig::new(&repo_dir, &state_dir).with_run_id("det-run"));

    // Pre-populate a build cache seed under <state_dir>/cache-seeds.
    let seed_src = root.join("seed-src");
    fs::create_dir_all(&seed_src).unwrap();
    fs::write(seed_src.join("deps.bin"), b"cached-artifact").unwrap();
    let build_cache = workspace.build_seed_cache().await.unwrap();
    assert!(
        build_cache
            .promote_from("cargo", "key-1", &seed_src, &SeedPromoteOptions::default())
            .await
            .unwrap()
    );

    // Invalid lease_id rejected with WORKSPACE_INVALID_REF.
    let bad_lease_err = workspace
        .checkout(CheckoutMode::Detached {
            commit: head_sha.clone(),
            lease_id: Some("../bad".to_owned()),
            seed: None,
        })
        .await
        .unwrap_err();
    assert_eq!(bad_lease_err.code(), "WORKSPACE_INVALID_REF");

    // Nonexistent commit fails cleanly with WORKSPACE_GIT_FAILED and leaves no lease dir.
    let bad_sha_err = workspace
        .checkout(CheckoutMode::Detached {
            commit: "0000000000000000000000000000000000000000".to_owned(),
            lease_id: Some("lease-missing".to_owned()),
            seed: None,
        })
        .await
        .unwrap_err();
    assert_eq!(bad_sha_err.code(), "WORKSPACE_GIT_FAILED");
    assert!(!workspace.worktrees_root().join("lease-missing").exists());

    // Concurrent detached leases with build seed hydration.
    let (l1, l2) = tokio::try_join!(
        workspace.checkout(CheckoutMode::Detached {
            commit: head_sha.clone(),
            lease_id: Some("lease-a".to_owned()),
            seed: Some(SeedSpec {
                namespace: "cargo".to_owned(),
                key: "key-1".to_owned(),
                env_var: Some("CARGO_TARGET_DIR".to_owned()),
                strip_paths: Vec::new(),
            }),
        }),
        workspace.checkout(CheckoutMode::Detached {
            commit: head_sha.clone(),
            lease_id: Some("lease-b".to_owned()),
            seed: None,
        }),
    )
    .unwrap();

    let cache_dir = l1.cache_dir().expect("cache_dir should be populated");
    assert_eq!(
        l1.env().get("CARGO_TARGET_DIR").map(String::as_str),
        Some(cache_dir.to_string_lossy().as_ref())
    );
    assert_eq!(
        fs::read_to_string(cache_dir.join("deps.bin")).unwrap(),
        "cached-artifact"
    );
    assert_eq!(
        fs::read_to_string(l2.path().join("README.md")).unwrap(),
        "hello\n"
    );
    #[cfg(target_os = "macos")]
    assert!(
        l1.used_cow_checkout() && l2.used_cow_checkout(),
        "macOS APFS checkout should use CoW commit seed"
    );

    // dispose() preserves worktrees_root while leases are active.
    workspace.dispose(&DisposeOptions::default()).await.unwrap();
    assert!(l1.path().exists());

    let l1_path = l1.path().to_path_buf();
    l1.release().await.unwrap();
    l2.release().await.unwrap();
    assert!(!l1_path.exists());

    // Default dispose() removes worktrees while keeping persistent seeds.
    workspace.dispose(&DisposeOptions::default()).await.unwrap();
    assert!(!workspace.worktrees_root().exists());
    assert!(state_dir.join("checkout-seeds").exists());

    // dispose(remove_seeds: true) cleans entire state_dir.
    workspace
        .dispose(&DisposeOptions { remove_seeds: true })
        .await
        .unwrap();
    assert!(!state_dir.exists());

    cleanup_dir(&root);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn branch_checkout_create_commit_exclude_persist_resume_and_reprovision() {
    let root = make_temp_dir("cadre-ws-branch");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir)
            .with_run_id("branch-run")
            .with_checkout_strategy(CheckoutStrategy::GitWorktree),
    );

    let lease = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/test".to_owned(),
            base_ref: Some(head_sha.clone()),
            resume: false,
            worktree_path: None,
            seed: None,
        })
        .await
        .unwrap();
    assert!(!lease.used_cow_checkout());
    assert_eq!(lease.base_commit(), head_sha);

    // Clean worktree -> commit_changes returns Ok(None).
    assert_eq!(
        lease.commit_changes("empty", None, &[]).await.unwrap(),
        None
    );

    // Commit with exclude_paths leaves excluded file unstaged and honors custom author.
    fs::write(lease.path().join("keep.txt"), b"kept\n").unwrap();
    fs::write(lease.path().join("skip.txt"), b"skipped\n").unwrap();
    let custom_author = CommitAuthor {
        name: "Custom Agent".to_owned(),
        email: "agent@cadre.local".to_owned(),
    };
    let new_sha = lease
        .commit_changes("add kept", Some(&custom_author), &["skip.txt"])
        .await
        .unwrap()
        .expect("dirty tree should produce a commit SHA");
    assert_eq!(new_sha.len(), 40);

    let show_out = workspace
        .git()
        .run_in_cwd(
            lease.path(),
            &["show", "--stat", "--format=%an <%ae>", &new_sha],
            &BTreeMap::new(),
        )
        .await
        .unwrap();
    assert!(show_out.stdout.contains("Custom Agent <agent@cadre.local>"));
    assert!(show_out.stdout.contains("keep.txt"));
    assert!(!show_out.stdout.contains("skip.txt"));

    // Persist branch worktree so a later session can resume it.
    let wt_path = lease.persist();
    assert!(wt_path.is_dir());

    // Resume existing branch worktree.
    let resumed = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/test".to_owned(),
            base_ref: None,
            resume: true,
            worktree_path: Some(wt_path.clone()),
            seed: None,
        })
        .await
        .unwrap();
    assert_eq!(resumed.base_commit(), new_sha);
    assert_eq!(
        fs::read_to_string(resumed.path().join("keep.txt")).unwrap(),
        "kept\n"
    );
    let wt_path = resumed.persist();

    // Non-resume on existing branch + existing dir re-provisions cleanly.
    let reprovisioned = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/test".to_owned(),
            base_ref: None,
            resume: false,
            worktree_path: Some(wt_path),
            seed: None,
        })
        .await
        .unwrap();
    assert_eq!(reprovisioned.base_commit(), new_sha);
    assert!(!reprovisioned.path().join("skip.txt").exists());
    reprovisioned.release().await.unwrap();

    // Also verify existing-branch checkout under `CheckoutStrategy::Auto` (CoW commit-seed)
    // checks out the branch's tip commit rather than resetting to source HEAD.
    let cow_workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir)
            .with_run_id("branch-cow-run")
            .with_checkout_strategy(CheckoutStrategy::Auto),
    );
    let cow_branch = cow_workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/test".to_owned(),
            base_ref: None,
            resume: false,
            worktree_path: None,
            seed: None,
        })
        .await
        .unwrap();
    assert_eq!(cow_branch.base_commit(), new_sha);
    assert_eq!(
        fs::read_to_string(cow_branch.path().join("keep.txt")).unwrap(),
        "kept\n"
    );
    cow_branch.release().await.unwrap();
    cow_workspace
        .dispose(&DisposeOptions::default())
        .await
        .unwrap();

    workspace
        .dispose(&DisposeOptions { remove_seeds: true })
        .await
        .unwrap();

    cleanup_dir(&root);
}

#[tokio::test]
async fn isolated_commit_has_single_commit_history_and_detects_dot_git_tampering() {
    let root = make_temp_dir("cadre-ws-isolated");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let _c1 = init_repo(&repo_dir).await;

    let git = GitClient::new();
    fs::write(repo_dir.join("README.md"), b"second commit\n").unwrap();
    git.add_all(&repo_dir).await.unwrap();
    let c2 = git
        .commit(&repo_dir, "second", &CommitAuthor::default())
        .await
        .unwrap();

    let workspace =
        GitWorkspace::new(GitWorkspaceConfig::new(&repo_dir, &state_dir).with_run_id("iso-run"));

    // Valid isolated checkout: exactly 1 commit in history, readable files, no leaked .index-*.
    let content = workspace
        .with_isolated_commit(c2.clone(), None, |lease| {
            let path = lease.path().to_path_buf();
            let git_client = workspace.git().clone();
            async move {
                let count = git_client
                    .run_in_cwd(&path, &["rev-list", "--count", "HEAD"], &BTreeMap::new())
                    .await?;
                assert_eq!(count.stdout.trim(), "1");
                Ok(fs::read_to_string(path.join("README.md")).unwrap())
            }
        })
        .await
        .unwrap();
    assert_eq!(content, "second commit\n");

    let commits_dir = state_dir.join("checkout-seeds/commits");
    if commits_dir.is_dir() {
        let leaked_index: Vec<String> = fs::read_dir(&commits_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".index-") || n.starts_with(".stage-"))
            .collect();
        assert!(
            leaked_index.is_empty(),
            "leaked temp files: {leaked_index:?}"
        );
    }

    // Tampering .git pointer content triggers WORKSPACE_TAMPER_DETECTED automatically.
    let err_modified = workspace
        .with_isolated_commit(c2.clone(), None, |lease| {
            let dot_git = lease.path().join(".git");
            async move {
                fs::remove_file(&dot_git).unwrap();
                fs::write(&dot_git, b"gitdir: /evil\n").unwrap();
                Ok(())
            }
        })
        .await
        .unwrap_err();
    assert_eq!(err_modified.code(), "WORKSPACE_TAMPER_DETECTED");

    // Deleting .git pointer triggers WORKSPACE_TAMPER_DETECTED.
    let err_deleted = workspace
        .with_isolated_commit(c2.clone(), None, |lease| {
            let dot_git = lease.path().join(".git");
            async move {
                fs::remove_file(&dot_git).unwrap();
                Ok(())
            }
        })
        .await
        .unwrap_err();
    assert_eq!(err_deleted.code(), "WORKSPACE_TAMPER_DETECTED");

    // Replacing .git pointer with a directory triggers WORKSPACE_TAMPER_DETECTED
    // both on validate() AND on commit_changes().
    let lease = workspace
        .checkout(CheckoutMode::IsolatedCommit {
            commit: c2,
            seed: None,
        })
        .await
        .unwrap();
    let dot_git = lease.path().join(".git");
    fs::remove_file(&dot_git).unwrap();
    fs::create_dir_all(&dot_git).unwrap();
    assert_eq!(
        lease.validate().await.unwrap_err().code(),
        "WORKSPACE_TAMPER_DETECTED"
    );
    assert_eq!(
        lease
            .commit_changes("should fail", None, &[])
            .await
            .unwrap_err()
            .code(),
        "WORKSPACE_TAMPER_DETECTED"
    );
    lease.release().await.unwrap();

    cleanup_dir(&root);
}

#[tokio::test]
async fn prune_orphans_respects_active_leases_branches_and_max_age() {
    let root = make_temp_dir("cadre-ws-prune");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let workspace =
        GitWorkspace::new(GitWorkspaceConfig::new(&repo_dir, &state_dir).with_run_id("prune-run"));

    let active_lease = workspace
        .checkout(CheckoutMode::Detached {
            commit: head_sha.clone(),
            lease_id: Some("active-lease".to_owned()),
            seed: None,
        })
        .await
        .unwrap();

    let branch_lease = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/keep-me".to_owned(),
            base_ref: Some(head_sha),
            resume: false,
            worktree_path: None,
            seed: None,
        })
        .await
        .unwrap();
    let branch_path = branch_lease.persist();

    let orphan_private = workspace.worktrees_root().join("private-crashed-123");
    let orphan_lease = workspace.worktrees_root().join("lease-crashed-456");
    fs::create_dir_all(&orphan_private).unwrap();
    fs::create_dir_all(&orphan_lease).unwrap();

    // Large max_age skips freshly created orphan directories.
    let skipped = workspace
        .prune_orphans(&PruneOrphansOptions {
            include_branches: false,
            max_age: Some(Duration::from_secs(3600)),
        })
        .await
        .unwrap();
    assert_eq!(skipped, Vec::<PathBuf>::new());
    assert!(orphan_private.exists());
    assert!(orphan_lease.exists());

    // Default prune removes orphans while preserving active lease and persisted branch-*.
    let mut pruned = workspace
        .prune_orphans(&PruneOrphansOptions::default())
        .await
        .unwrap();
    pruned.sort();
    let mut expected = vec![orphan_lease.clone(), orphan_private.clone()];
    expected.sort();
    assert_eq!(pruned, expected);
    assert!(!orphan_private.exists());
    assert!(!orphan_lease.exists());
    assert!(active_lease.path().exists());
    assert!(branch_path.exists());

    // include_branches: true also removes persisted branch-* while preserving active lease.
    let pruned_branches = workspace
        .prune_orphans(&PruneOrphansOptions {
            include_branches: true,
            max_age: None,
        })
        .await
        .unwrap();
    assert_eq!(pruned_branches, vec![branch_path.clone()]);
    assert!(!branch_path.exists());
    assert!(active_lease.path().exists());

    active_lease.release().await.unwrap();
    workspace
        .dispose(&DisposeOptions { remove_seeds: true })
        .await
        .unwrap();
    cleanup_dir(&root);
}

#[tokio::test]
async fn dropping_unreleased_lease_cleans_up_directory_and_rejects_flag_injection() {
    let root = make_temp_dir("cadre-ws-drop");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let workspace =
        GitWorkspace::new(GitWorkspaceConfig::new(&repo_dir, &state_dir).with_run_id("drop-run"));

    // Flag-injection attempts rejected with WORKSPACE_INVALID_REF.
    assert_eq!(
        workspace
            .checkout(CheckoutMode::Detached {
                commit: "--upload-pack=evil".to_owned(),
                lease_id: None,
                seed: None,
            })
            .await
            .unwrap_err()
            .code(),
        "WORKSPACE_INVALID_REF"
    );
    assert_eq!(
        workspace
            .checkout(CheckoutMode::Branch {
                name: "--detach".to_owned(),
                base_ref: Some(head_sha.clone()),
                resume: false,
                worktree_path: None,
                seed: None,
            })
            .await
            .unwrap_err()
            .code(),
        "WORKSPACE_INVALID_REF"
    );

    // Dropping leases without calling release().await cleans up their directories on disk.
    let detached_root: PathBuf;
    let isolated_root: PathBuf;
    {
        let detached = workspace
            .checkout(CheckoutMode::Detached {
                commit: head_sha.clone(),
                lease_id: Some("dropped-det".to_owned()),
                seed: None,
            })
            .await
            .unwrap();
        detached_root = detached.lease_root().to_path_buf();
        assert!(detached_root.exists());

        let isolated = workspace
            .checkout(CheckoutMode::IsolatedCommit {
                commit: head_sha,
                seed: None,
            })
            .await
            .unwrap();
        isolated_root = isolated.lease_root().to_path_buf();
        assert!(isolated_root.exists());
    }

    assert!(
        !detached_root.exists(),
        "Drop must remove detached lease root"
    );
    assert!(
        !isolated_root.exists(),
        "Drop must remove isolated lease root"
    );

    // Allow spawned background `git worktree prune` task a moment to complete.
    tokio::time::sleep(Duration::from_millis(100)).await;
    cleanup_dir(&root);
}

/// Child-process worker invoked by `multiprocess_git_workspace_checkout_is_race_free`.
#[test]
#[ignore = "helper entry point spawned by multiprocess_git_workspace_checkout_is_race_free"]
fn multiprocess_workspace_worker() {
    let Ok(repo_dir) = std::env::var("CADRE_WS_TEST_REPO") else {
        return;
    };
    let state_dir = PathBuf::from(std::env::var("CADRE_WS_TEST_STATE").unwrap());
    let head_sha = std::env::var("CADRE_WS_TEST_HEAD").unwrap();
    let worker_id = std::env::var("CADRE_WS_TEST_WORKER").unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async move {
        let workspace = GitWorkspace::new(
            GitWorkspaceConfig::new(PathBuf::from(repo_dir), state_dir)
                .with_run_id(format!("mp-run-{worker_id}")),
        );

        // 1. Acquire and release 2 detached leases racing on the shared commit seed & repo lock.
        for iter in 0..2usize {
            let lease = workspace
                .checkout(CheckoutMode::Detached {
                    commit: head_sha.clone(),
                    lease_id: Some(format!("w{worker_id}-det-{iter}")),
                    seed: None,
                })
                .await
                .unwrap();
            assert_eq!(
                fs::read_to_string(lease.path().join("README.md")).unwrap(),
                "hello\n"
            );
            lease.validate().await.unwrap();
            lease.release().await.unwrap();
        }

        // 2. Create a worker-specific branch, commit a file, and release cleanly.
        let branch_name = format!("mp/worker-{worker_id}");
        let branch_lease = workspace
            .checkout(CheckoutMode::Branch {
                name: branch_name,
                base_ref: Some(head_sha.clone()),
                resume: false,
                worktree_path: None,
                seed: None,
            })
            .await
            .unwrap();
        fs::write(
            branch_lease.path().join(format!("worker-{worker_id}.txt")),
            format!("from worker {worker_id}\n"),
        )
        .unwrap();
        let committed = branch_lease
            .commit_changes(&format!("worker {worker_id} commit"), None, &[])
            .await
            .unwrap();
        assert!(committed.is_some());
        branch_lease.release().await.unwrap();

        // 3. Isolated single-commit checkout with automatic validation.
        let text = workspace
            .with_isolated_commit(head_sha, None, |lease| {
                let p = lease.path().join("README.md");
                async move { Ok(fs::read_to_string(p).unwrap()) }
            })
            .await
            .unwrap();
        assert_eq!(text, "hello\n");
    });
}

#[tokio::test]
async fn multiprocess_git_workspace_checkout_is_race_free() {
    let root = make_temp_dir("cadre-ws-multiproc");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let exe = std::env::current_exe().unwrap();
    let workers = 4usize;
    let mut children = Vec::with_capacity(workers);

    for worker in 0..workers {
        let child = Command::new(&exe)
            .args([
                "--exact",
                "multiprocess_workspace_worker",
                "--ignored",
                "--nocapture",
            ])
            .env("CADRE_WS_TEST_REPO", &repo_dir)
            .env("CADRE_WS_TEST_STATE", &state_dir)
            .env("CADRE_WS_TEST_HEAD", &head_sha)
            .env("CADRE_WS_TEST_WORKER", worker.to_string())
            .spawn()
            .expect("failed to spawn workspace worker");
        children.push(child);
    }

    for mut child in children {
        let status = child.wait().unwrap();
        assert!(status.success(), "workspace worker failed: {status}");
    }

    // Verify all worker branches were created cleanly and no worktrees remain leaked.
    let git = GitClient::new();
    let git_dir = git.resolve_git_dir(&repo_dir).await.unwrap();
    for worker in 0..workers {
        let branch = format!("mp/worker-{worker}");
        assert!(
            git.branch_exists(&git_dir, &branch).await.unwrap(),
            "missing branch {branch} after multi-process run"
        );
    }

    let remaining = git.worktree_list(&git_dir).await.unwrap();
    assert_eq!(
        remaining.len(),
        1,
        "expected only main repo worktree remaining, found {remaining:?}"
    );

    cleanup_dir(&root);
}

#[tokio::test]
async fn lease_release_and_drop_succeed_when_cancellation_token_already_cancelled() {
    let root = make_temp_dir("cadre-ws-cancel-release");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let cancel = CancellationToken::new();
    let workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir)
            .with_run_id("cancel-run")
            .with_cancellation(cancel.clone()),
    );

    // Promote a build seed so the branch lease also owns an extra sibling cache directory.
    let seed_src = root.join("seed-src");
    fs::create_dir_all(&seed_src).unwrap();
    fs::write(seed_src.join("cache.dat"), b"seed-data").unwrap();
    let build_cache = workspace.build_seed_cache().await.unwrap();
    assert!(
        build_cache
            .promote_from("cargo", "k1", &seed_src, &SeedPromoteOptions::default())
            .await
            .unwrap()
    );

    let detached = workspace
        .checkout(CheckoutMode::Detached {
            commit: head_sha.clone(),
            lease_id: Some("cancel-det".to_owned()),
            seed: None,
        })
        .await
        .unwrap();
    let branch = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/cancel-release".to_owned(),
            base_ref: Some(head_sha.clone()),
            resume: false,
            worktree_path: None,
            seed: Some(SeedSpec {
                namespace: "cargo".to_owned(),
                key: "k1".to_owned(),
                env_var: None,
                strip_paths: Vec::new(),
            }),
        })
        .await
        .unwrap();
    let isolated = workspace
        .checkout(CheckoutMode::IsolatedCommit {
            commit: head_sha.clone(),
            seed: None,
        })
        .await
        .unwrap();
    let dropped_lease = workspace
        .checkout(CheckoutMode::Detached {
            commit: head_sha,
            lease_id: Some("cancel-drop".to_owned()),
            seed: None,
        })
        .await
        .unwrap();

    let det_root = detached.lease_root().to_path_buf();
    let branch_root = branch.lease_root().to_path_buf();
    let branch_cache = branch.cache_dir().unwrap().to_path_buf();
    let iso_root = isolated.lease_root().to_path_buf();
    let drop_root = dropped_lease.lease_root().to_path_buf();

    // Cancel the shared token BEFORE releasing or dropping any leases.
    cancel.cancel();

    detached
        .release()
        .await
        .expect("detached lease release must succeed after cancellation");
    branch
        .release()
        .await
        .expect("branch lease release must succeed after cancellation");
    isolated
        .release()
        .await
        .expect("isolated lease release must succeed after cancellation");
    drop(dropped_lease);

    assert!(!det_root.exists());
    assert!(!branch_root.exists());
    assert!(!branch_cache.exists());
    assert!(!iso_root.exists());
    assert!(!drop_root.exists());

    // Give the Drop background `git worktree prune` task a moment to complete.
    tokio::time::sleep(Duration::from_millis(150)).await;

    let git = GitClient::new();
    let git_dir = git.resolve_git_dir(&repo_dir).await.unwrap();
    let remaining = git.worktree_list(&git_dir).await.unwrap();
    assert_eq!(
        remaining.len(),
        1,
        "all cancelled worktrees must be pruned from git metadata, found {remaining:?}"
    );

    cleanup_dir(&root);
}

#[tokio::test]
async fn prune_orphans_preserves_active_and_persisted_seeded_branch_caches() {
    let root = make_temp_dir("cadre-ws-branch-cache-prune");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir).with_run_id("branch-cache-run"),
    );

    let seed_src = root.join("seed-src");
    fs::create_dir_all(&seed_src).unwrap();
    fs::write(seed_src.join("artifact.o"), b"compiled-obj").unwrap();
    let build_cache = workspace.build_seed_cache().await.unwrap();
    assert!(
        build_cache
            .promote_from(
                "cargo",
                "branch-k",
                &seed_src,
                &SeedPromoteOptions::default()
            )
            .await
            .unwrap()
    );

    let branch_lease = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/seeded-branch".to_owned(),
            base_ref: Some(head_sha),
            resume: false,
            worktree_path: None,
            seed: Some(SeedSpec {
                namespace: "cargo".to_owned(),
                key: "branch-k".to_owned(),
                env_var: Some("CARGO_TARGET_DIR".to_owned()),
                strip_paths: Vec::new(),
            }),
        })
        .await
        .unwrap();
    let branch_wt = branch_lease.path().to_path_buf();
    let branch_cache = branch_lease.cache_dir().unwrap().to_path_buf();
    assert!(branch_cache.join("artifact.o").is_file());

    // While active, NEITHER default prune NOR include_branches prune may delete the
    // active branch worktree or its `cache-branch-*` directory.
    let pruned_active_default = workspace
        .prune_orphans(&PruneOrphansOptions::default())
        .await
        .unwrap();
    assert_eq!(pruned_active_default, Vec::<PathBuf>::new());
    assert!(branch_wt.is_dir());
    assert!(branch_cache.join("artifact.o").is_file());

    let pruned_active_all = workspace
        .prune_orphans(&PruneOrphansOptions {
            include_branches: true,
            max_age: None,
        })
        .await
        .unwrap();
    assert_eq!(pruned_active_all, Vec::<PathBuf>::new());
    assert!(branch_wt.is_dir());
    assert!(branch_cache.join("artifact.o").is_file());

    // Once persisted, default prune must STILL preserve BOTH branch-* and cache-branch-*.
    let _persisted_path = branch_lease.persist();
    let pruned_persisted_default = workspace
        .prune_orphans(&PruneOrphansOptions::default())
        .await
        .unwrap();
    assert_eq!(pruned_persisted_default, Vec::<PathBuf>::new());
    assert!(branch_wt.is_dir());
    assert!(branch_cache.join("artifact.o").is_file());

    // include_branches: true prunes BOTH persisted branch-* and cache-branch-*.
    let mut pruned_persisted_all = workspace
        .prune_orphans(&PruneOrphansOptions {
            include_branches: true,
            max_age: None,
        })
        .await
        .unwrap();
    pruned_persisted_all.sort();
    let mut expected = vec![branch_wt.clone(), branch_cache.clone()];
    expected.sort();
    assert_eq!(pruned_persisted_all, expected);
    assert!(!branch_wt.exists());
    assert!(!branch_cache.exists());

    cleanup_dir(&root);
}

#[tokio::test]
async fn checkout_branch_setup_failure_rolls_back_new_worktree_but_preserves_resumed() {
    let root = make_temp_dir("cadre-ws-branch-rollback");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir).with_run_id("branch-rb-run"),
    );

    // Plant an unsafe seed containing `.GIT` directly in the cache store so `seed_to`
    // rejects it with `WORKSPACE_SEED_UNSAFE` during `hydrate_seed_if_requested`.
    let build_cache = workspace.build_seed_cache().await.unwrap();
    let poisoned_seed = build_cache.get_seed_path("cargo", "poisoned").unwrap();
    fs::create_dir_all(poisoned_seed.join(".GIT")).unwrap();
    fs::write(poisoned_seed.join(".GIT/HEAD"), b"ref: refs/heads/main\n").unwrap();

    let bad_seed = SeedSpec {
        namespace: "cargo".to_owned(),
        key: "poisoned".to_owned(),
        env_var: None,
        strip_paths: Vec::new(),
    };

    // 1. Brand-new branch whose seed hydration fails must roll back the worktree,
    //    newly created branch ref, and cache dir.
    let err = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/rollback-new".to_owned(),
            base_ref: Some(head_sha.clone()),
            resume: false,
            worktree_path: None,
            seed: Some(bad_seed.clone()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), "WORKSPACE_SEED_UNSAFE");

    let wt_dir = workspace.worktrees_root().join("branch-feat_rollback-new");
    let cache_dir = workspace
        .worktrees_root()
        .join("cache-branch-feat_rollback-new");
    assert!(
        !wt_dir.exists(),
        "failed new branch checkout must remove worktree dir"
    );
    assert!(
        !cache_dir.exists(),
        "failed new branch checkout must remove newly created cache dir"
    );

    let git = GitClient::new();
    let git_dir = git.resolve_git_dir(&repo_dir).await.unwrap();
    assert!(
        !git.branch_exists(&git_dir, "feat/rollback-new")
            .await
            .unwrap(),
        "failed new branch checkout must delete newly created branch ref"
    );
    assert_eq!(git.worktree_list(&git_dir).await.unwrap().len(), 1);

    // 2. Resumed branch whose seed hydration fails must NOT destroy the existing worktree
    //    or existing branch ref.
    let existing = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/keep-resumed".to_owned(),
            base_ref: Some(head_sha),
            resume: false,
            worktree_path: None,
            seed: None,
        })
        .await
        .unwrap();
    let marker = existing.path().join("important-work.txt");
    fs::write(&marker, b"do not lose me").unwrap();
    let existing_path = existing.persist();

    let resume_err = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/keep-resumed".to_owned(),
            base_ref: None,
            resume: true,
            worktree_path: Some(existing_path.clone()),
            seed: Some(bad_seed),
        })
        .await
        .unwrap_err();
    assert_eq!(resume_err.code(), "WORKSPACE_SEED_UNSAFE");
    assert!(existing_path.is_dir());
    assert_eq!(fs::read_to_string(&marker).unwrap(), "do not lose me");
    assert!(
        git.branch_exists(&git_dir, "feat/keep-resumed")
            .await
            .unwrap()
    );

    workspace.remove_worktree(&existing_path).await.unwrap();
    cleanup_dir(&root);
}

#[tokio::test]
async fn cow_new_branch_rollback_deletes_created_branch_ref_on_failure() {
    let root = make_temp_dir("cadre-ws-cow-branch-rb");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    // Warm the commit seed first so `ensure_commit_seed` returns immediately from cache.
    let warm_ws =
        GitWorkspace::new(GitWorkspaceConfig::new(&repo_dir, &state_dir).with_run_id("warm-run"));
    let warm_lease = warm_ws
        .checkout(CheckoutMode::Detached {
            commit: head_sha.clone(),
            lease_id: Some("warm".to_owned()),
            seed: None,
        })
        .await
        .unwrap();
    warm_lease.release().await.unwrap();

    // Use a zero CoW timeout so `add_worktree_locked(..., NewBranch, true)` creates
    // `refs/heads/feat/cow-rb` and then `CowFs::clone_dir` immediately times out.
    let timeout_ws = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir)
            .with_run_id("cow-rb-run")
            .with_checkout_strategy(CheckoutStrategy::Auto)
            .with_cow_timeout(Some(Duration::ZERO)),
    );
    let err = timeout_ws
        .checkout(CheckoutMode::Branch {
            name: "feat/cow-rb".to_owned(),
            base_ref: Some(head_sha.clone()),
            resume: false,
            worktree_path: None,
            seed: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), "WORKSPACE_TIMEOUT");

    let git = GitClient::new();
    let git_dir = git.resolve_git_dir(&repo_dir).await.unwrap();
    assert!(
        !git.branch_exists(&git_dir, "feat/cow-rb").await.unwrap(),
        "branch ref created during failed CoW checkout must be rolled back"
    );
    assert_eq!(git.worktree_list(&git_dir).await.unwrap().len(), 1);

    // Subsequent checkout of the same new branch name succeeds cleanly.
    let ok_lease = warm_ws
        .checkout(CheckoutMode::Branch {
            name: "feat/cow-rb".to_owned(),
            base_ref: Some(head_sha),
            resume: false,
            worktree_path: None,
            seed: None,
        })
        .await
        .unwrap();
    ok_lease.release().await.unwrap();

    cleanup_dir(&root);
}

#[tokio::test]
async fn commit_changes_returns_none_for_excluded_only_changes() {
    let root = make_temp_dir("cadre-ws-exclude-only");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir)
            .with_run_id("exclude-only-run")
            .with_checkout_strategy(CheckoutStrategy::GitWorktree),
    );
    let lease = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/exclude-only".to_owned(),
            base_ref: Some(head_sha),
            resume: false,
            worktree_path: None,
            seed: None,
        })
        .await
        .unwrap();

    // Only an untracked excluded file is present -> Ok(None).
    fs::write(lease.path().join("ephemeral.log"), b"ignored\n").unwrap();
    assert_eq!(
        lease
            .commit_changes("should not commit", None, &["ephemeral.log"])
            .await
            .unwrap(),
        None
    );

    // Also modify a tracked file AND exclude both -> still Ok(None).
    fs::write(lease.path().join("README.md"), b"modified but excluded\n").unwrap();
    assert_eq!(
        lease
            .commit_changes("still nothing", None, &["ephemeral.log", "README.md"])
            .await
            .unwrap(),
        None
    );

    lease.release().await.unwrap();
    cleanup_dir(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn isolated_commit_validate_rejects_symlinked_shallow_file() {
    let root = make_temp_dir("cadre-ws-shallow-sym");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir).with_run_id("shallow-sym-run"),
    );

    let lease = workspace
        .checkout(CheckoutMode::IsolatedCommit {
            commit: head_sha.clone(),
            seed: None,
        })
        .await
        .unwrap();

    let decoy = root.join("decoy-shallow");
    fs::write(&decoy, format!("{head_sha}\n")).unwrap();

    let shallow_path = lease.lease_root().join("repo.git/shallow");
    fs::remove_file(&shallow_path).unwrap();
    std::os::unix::fs::symlink(&decoy, &shallow_path).unwrap();

    let err = lease.validate().await.unwrap_err();
    assert_eq!(err.code(), "WORKSPACE_TAMPER_DETECTED");

    lease.release().await.unwrap();
    cleanup_dir(&root);
}

#[tokio::test]
async fn prune_orphans_preserves_resumed_branch_with_explicit_worktree_path() {
    let root = make_temp_dir("cadre-ws-prune-resumed-path");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    // On Unix, also exercise a symlinked `worktrees_root` so canonicalized deepest-ancestor
    // matching is tested against canonical `persisted_path`.
    #[cfg(unix)]
    let configured_wt_root = {
        let real_wt_root = state_dir.join("real-worktrees/run-1");
        fs::create_dir_all(&real_wt_root).unwrap();
        let link_wt_root = state_dir.join("link-worktrees");
        std::os::unix::fs::symlink(&real_wt_root, &link_wt_root).unwrap();
        link_wt_root
    };
    #[cfg(not(unix))]
    let configured_wt_root = state_dir.join("worktrees/run-1");

    let workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir)
            .with_run_id("resume-prune-run")
            .with_worktrees_root(&configured_wt_root)
            .with_checkout_strategy(CheckoutStrategy::GitWorktree),
    );

    let initial = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/resumed-active".to_owned(),
            base_ref: Some(head_sha),
            resume: false,
            worktree_path: None,
            seed: None,
        })
        .await
        .unwrap();
    let marker = initial.path().join("wip.txt");
    fs::write(&marker, b"live-work").unwrap();
    let persisted_path = initial.persist();

    // Resume with explicit `worktree_path: Some(persisted_path)`.
    let resumed = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/resumed-active".to_owned(),
            base_ref: None,
            resume: true,
            worktree_path: Some(persisted_path.clone()),
            seed: None,
        })
        .await
        .unwrap();

    // While the resumed lease is active, even `include_branches: true` MUST preserve it.
    let pruned_while_active = workspace
        .prune_orphans(&PruneOrphansOptions {
            include_branches: true,
            max_age: None,
        })
        .await
        .unwrap();
    assert_eq!(pruned_while_active, Vec::<PathBuf>::new());
    assert!(persisted_path.is_dir());
    assert_eq!(fs::read_to_string(&marker).unwrap(), "live-work");

    // After persisting again (no longer active), `include_branches: true` prunes it.
    let _ = resumed.persist();
    let pruned_after_persist = workspace
        .prune_orphans(&PruneOrphansOptions {
            include_branches: true,
            max_age: None,
        })
        .await
        .unwrap();
    assert_eq!(pruned_after_persist.len(), 1);
    assert!(!persisted_path.exists());

    cleanup_dir(&root);
}

#[tokio::test]
async fn prune_orphans_preserves_custom_worktree_paths_inside_worktrees_root_with_refcounting() {
    let root = make_temp_dir("cadre-ws-prune-custom-path");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    let workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir)
            .with_run_id("custom-prune-run")
            .with_checkout_strategy(CheckoutStrategy::GitWorktree),
    );

    // 1. Single custom nested path inside `worktrees_root` (not prefixed with `branch-`).
    let custom_wt = workspace.worktrees_root().join("custom-slot/nested/wt-one");
    let custom_lease = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/custom-inside".to_owned(),
            base_ref: Some(head_sha.clone()),
            resume: false,
            worktree_path: Some(custom_wt),
            seed: None,
        })
        .await
        .unwrap();
    assert!(custom_lease.path().is_dir());

    // Plant an unrelated orphan alongside it to ensure pruning still works for real orphans.
    let orphan_dir = workspace.worktrees_root().join("stale-orphan");
    fs::create_dir_all(&orphan_dir).unwrap();

    // Default `prune_orphans()` must remove `stale-orphan` but preserve `custom-slot/...`.
    let pruned = workspace
        .prune_orphans(&PruneOrphansOptions::default())
        .await
        .unwrap();
    assert_eq!(pruned, vec![orphan_dir.clone()]);
    assert!(!orphan_dir.exists());
    assert!(custom_lease.path().is_dir());

    custom_lease.release().await.unwrap();
    // Clean up now-empty parent directories inside `worktrees_root` via prune.
    let _ = workspace
        .prune_orphans(&PruneOrphansOptions::default())
        .await
        .unwrap();

    // 2. Two concurrent leases sharing the same top-level entry under `worktrees_root`
    //    verify refcounting: releasing the first must NOT expose the second to pruning.
    let shared_a = workspace.worktrees_root().join("shared-group/wt-a");
    let shared_b = workspace.worktrees_root().join("shared-group/wt-b");
    let lease_a = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/shared-a".to_owned(),
            base_ref: Some(head_sha.clone()),
            resume: false,
            worktree_path: Some(shared_a),
            seed: None,
        })
        .await
        .unwrap();
    let lease_b = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/shared-b".to_owned(),
            base_ref: Some(head_sha),
            resume: false,
            worktree_path: Some(shared_b),
            seed: None,
        })
        .await
        .unwrap();
    let lease_b_path = lease_b.path().to_path_buf();

    lease_a.release().await.unwrap();

    let pruned_while_b_active = workspace
        .prune_orphans(&PruneOrphansOptions::default())
        .await
        .unwrap();
    assert_eq!(pruned_while_b_active, Vec::<PathBuf>::new());
    assert!(
        lease_b_path.is_dir(),
        "shared top-level entry must remain active while second lease is still live"
    );

    lease_b.release().await.unwrap();
    let pruned_after_both = workspace
        .prune_orphans(&PruneOrphansOptions::default())
        .await
        .unwrap();
    assert_eq!(
        pruned_after_both,
        vec![workspace.worktrees_root().join("shared-group")]
    );

    cleanup_dir(&root);
}

#[tokio::test]
async fn prune_orphans_max_age_guards_against_future_mtime_clock_skew() {
    let root = make_temp_dir("cadre-ws-prune-clock-skew");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let _head_sha = init_repo(&repo_dir).await;

    let workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir)
            .with_run_id("clock-skew-run")
            .with_checkout_strategy(CheckoutStrategy::GitWorktree),
    );
    fs::create_dir_all(workspace.worktrees_root()).unwrap();

    let future_entry = workspace.worktrees_root().join("future-orphan");
    let file = File::create(&future_entry).unwrap();
    let future_time = SystemTime::now() + Duration::from_secs(120);
    file.set_times(FileTimes::new().set_modified(future_time))
        .unwrap();
    drop(file);

    // With `max_age > 0`, a future-dated entry (minor clock skew) must be treated as
    // age 0 and NOT pruned.
    let pruned = workspace
        .prune_orphans(&PruneOrphansOptions {
            include_branches: false,
            max_age: Some(Duration::from_secs(60)),
        })
        .await
        .unwrap();
    assert_eq!(pruned, Vec::<PathBuf>::new());
    assert!(future_entry.exists());

    // With `max_age: None`, it is pruned normally.
    let pruned_all = workspace
        .prune_orphans(&PruneOrphansOptions::default())
        .await
        .unwrap();
    assert_eq!(pruned_all, vec![future_entry.clone()]);
    assert!(!future_entry.exists());

    cleanup_dir(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn checkout_preserves_existing_parent_dir_permissions_and_chmods_newly_created_dirs() {
    use std::os::unix::fs::PermissionsExt;

    let root = make_temp_dir("cadre-ws-parent-perms");
    let repo_dir = root.join("repo");
    let state_dir = root.join("state");
    let head_sha = init_repo(&repo_dir).await;

    // Pre-create an existing `worktrees_root` and an existing custom parent dir with `0o755`.
    let existing_wt_root = root.join("shared-wt-root");
    fs::create_dir_all(&existing_wt_root).unwrap();
    fs::set_permissions(&existing_wt_root, fs::Permissions::from_mode(0o755)).unwrap();

    let existing_custom_parent = root.join("existing-0755-parent");
    fs::create_dir_all(&existing_custom_parent).unwrap();
    fs::set_permissions(&existing_custom_parent, fs::Permissions::from_mode(0o755)).unwrap();

    let workspace = GitWorkspace::new(
        GitWorkspaceConfig::new(&repo_dir, &state_dir)
            .with_run_id("perms-run")
            .with_worktrees_root(&existing_wt_root)
            .with_checkout_strategy(CheckoutStrategy::GitWorktree),
    );

    // 1. Custom `worktree_path` directly under an existing `0o755` parent must leave the
    //    parent's permissions untouched (`0o755`).
    let lease_existing_parent = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/existing-parent-perms".to_owned(),
            base_ref: Some(head_sha.clone()),
            resume: false,
            worktree_path: Some(existing_custom_parent.join("wt-1")),
            seed: None,
        })
        .await
        .unwrap();
    assert_eq!(
        fs::metadata(&existing_custom_parent)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "existing custom parent directory permissions must not be modified"
    );
    lease_existing_parent.release().await.unwrap();

    // 2. Custom `worktree_path` under a newly created parent directory must chmod the new
    //    parent directory to `0o700` while leaving its existing `0o755` ancestor untouched.
    let new_parent = existing_custom_parent.join("newly-created-parent");
    let lease_new_parent = workspace
        .checkout(CheckoutMode::Branch {
            name: "feat/new-parent-perms".to_owned(),
            base_ref: Some(head_sha.clone()),
            resume: false,
            worktree_path: Some(new_parent.join("wt-2")),
            seed: None,
        })
        .await
        .unwrap();
    assert_eq!(
        fs::metadata(&existing_custom_parent)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "existing ancestor directory permissions must remain untouched"
    );
    assert_eq!(
        fs::metadata(&new_parent).unwrap().permissions().mode() & 0o777,
        0o700,
        "newly created parent directory must receive 0o700 permissions"
    );
    lease_new_parent.release().await.unwrap();

    // 3. Detached checkout under existing `0o755` `worktrees_root` must leave `worktrees_root`
    //    at `0o755` while giving the newly created `lease_root` `0o700`.
    let detached = workspace
        .checkout(CheckoutMode::Detached {
            commit: head_sha,
            lease_id: Some("perm-lease".to_owned()),
            seed: None,
        })
        .await
        .unwrap();
    assert_eq!(
        fs::metadata(&existing_wt_root)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "existing worktrees_root permissions must not be modified"
    );
    assert_eq!(
        fs::metadata(detached.lease_root())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700,
        "newly created lease_root must receive 0o700 permissions"
    );
    detached.release().await.unwrap();

    cleanup_dir(&root);
}
