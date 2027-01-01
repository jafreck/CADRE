use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use cadre_sandbox::remove_tree_force;
use cadre_workspace::{
    AsyncFileLock, CheckoutMode, CheckoutModeKind, CheckoutRequest, CommitOptions, CommitResult,
    GitWorkspace, PruneOptions, PruneResult, ReleaseOptions, SeedConfig, WorkspaceConfig,
    WorkspaceError, WorkspaceErrorCode, WorkspaceLeaseInfo,
};
use schemars::schema_for;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct TestEnv {
    root: PathBuf,
    repo_root: PathBuf,
    worktrees_dir: PathBuf,
    cache_dir: PathBuf,
    commit1: String,
    commit2: String,
}

impl TestEnv {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!("cadre-ws-it-{label}-{}", Uuid::new_v4()));
        let repo_root = root.join("repo");
        let worktrees_dir = root.join("worktrees");
        let cache_dir = root.join("seed-cache");
        fs::create_dir_all(&repo_root).unwrap();

        run_git(&repo_root, &["init", "--quiet"]);
        run_git(&repo_root, &["config", "user.name", "CADRE Test"]);
        run_git(&repo_root, &["config", "user.email", "cadre@example.com"]);
        run_git(&repo_root, &["config", "commit.gpgsign", "false"]);

        fs::write(repo_root.join("README.md"), "initial\n").unwrap();
        fs::write(repo_root.join("tracked.txt"), "v1\n").unwrap();
        fs::write(repo_root.join("package-lock.json"), "{\"lock\":1}\n").unwrap();
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "initial commit"]);
        let commit1 = run_git(&repo_root, &["rev-parse", "HEAD"]);

        fs::write(repo_root.join("tracked.txt"), "v2\n").unwrap();
        run_git(&repo_root, &["add", "."]);
        run_git(&repo_root, &["commit", "-m", "second commit"]);
        let commit2 = run_git(&repo_root, &["rev-parse", "HEAD"]);

        // Create an unrelated secret branch that isolated private checkouts must never see.
        let main_branch = run_git(&repo_root, &["symbolic-ref", "--short", "HEAD"]);
        run_git(&repo_root, &["checkout", "-b", "secret-branch", "--quiet"]);
        fs::write(repo_root.join("secret.txt"), "top-secret\n").unwrap();
        run_git(&repo_root, &["add", "secret.txt"]);
        run_git(&repo_root, &["commit", "-m", "secret commit"]);
        run_git(&repo_root, &["checkout", &main_branch, "--quiet"]);

        Self {
            root,
            repo_root,
            worktrees_dir,
            cache_dir,
            commit1,
            commit2,
        }
    }

    fn config(&self) -> WorkspaceConfig {
        WorkspaceConfig {
            repo_root: self.repo_root.clone(),
            worktrees_dir: self.worktrees_dir.clone(),
            seed: None,
            git_executable: None,
        }
    }

    fn config_with_seed(&self) -> WorkspaceConfig {
        WorkspaceConfig {
            repo_root: self.repo_root.clone(),
            worktrees_dir: self.worktrees_dir.clone(),
            seed: Some(SeedConfig {
                cache_dir: self.cache_dir.clone(),
                lockfiles: vec!["package-lock.json".to_string()],
                seed_dirs: vec!["node_modules".to_string()],
                key_prefix: Some("it".to_string()),
            }),
            git_executable: None,
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = remove_tree_force(&self.root);
    }
}

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[tokio::test]
async fn detached_checkout_commit_with_excludes_and_release() {
    let env = TestEnv::new("detached");
    let lease = GitWorkspace::checkout(
        env.config(),
        CheckoutRequest::detached(Some(env.commit1.clone())),
    )
    .await
    .unwrap();

    assert_eq!(lease.info().mode, CheckoutModeKind::Detached);
    assert_eq!(lease.info().base_commit, env.commit1);
    assert_eq!(lease.info().branch_name, None);
    assert_eq!(lease.info().git_dir, lease.path().join(".git"));
    assert_eq!(
        fs::read_to_string(lease.path().join("tracked.txt")).unwrap(),
        "v1\n"
    );

    // Modify tracked file, add new file, and create excluded files/dirs (plus pre-stage one!).
    fs::write(lease.path().join("tracked.txt"), "edited\n").unwrap();
    fs::write(lease.path().join("added.txt"), "hello\n").unwrap();
    fs::write(lease.path().join("ignore-me.txt"), "secret\n").unwrap();
    fs::create_dir_all(lease.path().join("build/nested")).unwrap();
    fs::write(lease.path().join("build/nested/out.bin"), "binary\n").unwrap();
    run_git(lease.path(), &["add", "ignore-me.txt"]);

    let mut commit_opts = CommitOptions::new("apply agent edits");
    commit_opts.exclude_paths = vec!["ignore-me.txt".to_string(), "build".to_string()];
    commit_opts.author_name = Some("Agent Bot".to_string());
    commit_opts.author_email = Some("agent@example.com".to_string());

    let committed = lease.commit(&commit_opts).await.unwrap();
    assert!(!committed.empty);
    assert_eq!(committed.files_changed, 2);
    assert_ne!(committed.commit_sha, env.commit1);

    let committed_files = run_git(
        lease.path(),
        &[
            "show",
            "--pretty=format:",
            "--name-only",
            &committed.commit_sha,
        ],
    );
    let mut names: Vec<&str> = committed_files.lines().filter(|l| !l.is_empty()).collect();
    names.sort_unstable();
    assert_eq!(names, vec!["added.txt", "tracked.txt"]);
    assert_eq!(
        run_git(lease.path(), &["log", "-1", "--format=%an <%ae>"]),
        "Agent Bot <agent@example.com>"
    );

    // No-op commit with allow_empty=false preserves HEAD without adding a commit.
    let noop = lease.commit(&commit_opts).await.unwrap();
    assert!(noop.empty);
    assert_eq!(noop.files_changed, 0);
    assert_eq!(noop.commit_sha, committed.commit_sha);

    // Empty commit with allow_empty=true creates a new commit SHA.
    let mut empty_opts = CommitOptions::new("empty marker");
    empty_opts.exclude_paths = vec!["ignore-me.txt".to_string(), "build".to_string()];
    empty_opts.allow_empty = true;
    let empty_res = lease.commit(&empty_opts).await.unwrap();
    assert!(empty_res.empty);
    assert_eq!(empty_res.files_changed, 0);
    assert_ne!(empty_res.commit_sha, committed.commit_sha);

    // Create a read-only artifact to verify release restores permissions cleanly.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro_dir = lease.path().join("ro-artifacts");
        fs::create_dir_all(&ro_dir).unwrap();
        let ro_file = ro_dir.join("locked.txt");
        fs::write(&ro_file, "readonly").unwrap();
        fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
    }

    let wt_path = lease.path().to_path_buf();
    lease.release(ReleaseOptions::default()).await.unwrap();
    assert!(!wt_path.exists());
}

#[tokio::test]
async fn branch_checkout_resume_and_release_lifecycle() {
    let env = TestEnv::new("branch");
    let branch = "feat/session-1";

    let lease1 = GitWorkspace::checkout(
        env.config(),
        CheckoutRequest::branch(branch, Some(env.commit2.clone()), false),
    )
    .await
    .unwrap();
    let wt_path = lease1.path().to_path_buf();
    assert_eq!(lease1.info().mode, CheckoutModeKind::Branch);
    assert_eq!(lease1.info().branch_name.as_deref(), Some(branch));
    assert_eq!(lease1.info().base_commit, env.commit2);

    // Non-resume checkout of the same branch fails with AlreadyExists.
    let dup_err =
        GitWorkspace::checkout(env.config(), CheckoutRequest::branch(branch, None, false))
            .await
            .unwrap_err();
    assert_eq!(dup_err.code, WorkspaceErrorCode::AlreadyExists);

    fs::write(lease1.path().join("step1.txt"), "done\n").unwrap();
    let c1 = lease1.commit(&CommitOptions::new("step 1")).await.unwrap();
    assert!(!c1.empty);

    // Default release preserves branch worktree on disk for fast resume.
    lease1.release(ReleaseOptions::default()).await.unwrap();
    assert!(wt_path.exists());

    // Resume reuses the exact same worktree directory and commit state.
    let lease2 = GitWorkspace::checkout(env.config(), CheckoutRequest::branch(branch, None, true))
        .await
        .unwrap();
    assert_eq!(lease2.path(), wt_path.as_path());
    assert_eq!(lease2.info().base_commit, c1.commit_sha);
    assert_eq!(
        fs::read_to_string(lease2.path().join("step1.txt")).unwrap(),
        "done\n"
    );

    fs::write(lease2.path().join("step2.txt"), "more\n").unwrap();
    let c2 = lease2.commit(&CommitOptions::new("step 2")).await.unwrap();
    assert_ne!(c2.commit_sha, c1.commit_sha);

    // Explicit remove_branch_worktree=true removes the worktree dir while keeping the git branch.
    lease2
        .release(ReleaseOptions {
            promote_seed: false,
            remove_branch_worktree: true,
        })
        .await
        .unwrap();
    assert!(!wt_path.exists());
    assert_eq!(
        run_git(&env.repo_root, &["rev-parse", branch]),
        c2.commit_sha
    );

    // Resuming after worktree removal re-attaches the existing branch at c2!
    let lease3 = GitWorkspace::checkout(env.config(), CheckoutRequest::branch(branch, None, true))
        .await
        .unwrap();
    assert_eq!(lease3.info().base_commit, c2.commit_sha);
    assert!(lease3.path().join("step2.txt").exists());
    lease3
        .release(ReleaseOptions {
            promote_seed: false,
            remove_branch_worktree: true,
        })
        .await
        .unwrap();
    assert!(!wt_path.exists());
}

#[tokio::test]
async fn private_checkout_is_isolated_and_detects_git_tampering() {
    let env = TestEnv::new("private");

    // Export non-tip commit1 into an isolated single-commit private repo.
    let lease = GitWorkspace::checkout(
        env.config(),
        CheckoutRequest::private(Some(env.commit1.clone())),
    )
    .await
    .unwrap();

    assert_eq!(lease.info().mode, CheckoutModeKind::Private);
    assert_eq!(lease.info().base_commit, env.commit1);
    assert_eq!(lease.info().branch_name, None);
    assert_eq!(lease.info().git_dir, lease.path().join(".git"));

    // Verify complete isolation: exact single commit, zero refs, zero remotes,
    // genuine .git directory, no commondir, no alternates, no leaked secret branch files.
    let dot_git = lease.path().join(".git");
    let git_meta = fs::symlink_metadata(&dot_git).unwrap();
    assert!(git_meta.is_dir() && !git_meta.file_type().is_symlink());
    assert!(!dot_git.join("commondir").exists());
    assert!(!dot_git.join("objects/info/alternates").exists());
    assert!(!lease.path().join("secret.txt").exists());
    assert_eq!(run_git(lease.path(), &["rev-parse", "HEAD"]), env.commit1);
    assert_eq!(run_git(lease.path(), &["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(run_git(lease.path(), &["remote", "-v"]), "");
    let show_ref_out = Command::new("git")
        .current_dir(lease.path())
        .args(["show-ref"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&show_ref_out.stdout).trim(),
        "",
        "private repo must have zero shared refs"
    );

    // Committing inside private repo succeeds cleanly without touching source repo.
    fs::write(lease.path().join("isolated.txt"), "private change\n").unwrap();
    let mut opts = CommitOptions::new("private commit");
    opts.author_name = Some("Isolated".to_string());
    opts.author_email = Some("isolated@example.com".to_string());
    let res = lease.commit(&opts).await.unwrap();
    assert!(!res.empty);
    assert_eq!(res.files_changed, 1);

    // Verify the private commit does NOT exist in source repo.
    let in_source = Command::new("git")
        .current_dir(&env.repo_root)
        .args(["cat-file", "-e", &res.commit_sha])
        .status()
        .unwrap();
    assert!(!in_source.success());

    let p1 = lease.path().to_path_buf();
    lease.release(ReleaseOptions::default()).await.unwrap();
    assert!(!p1.exists());

    // Tamper test 1: replace `.git` dir with a file pointer to the host repo.
    let tampered1 = GitWorkspace::checkout(
        env.config(),
        CheckoutRequest::private(Some(env.commit1.clone())),
    )
    .await
    .unwrap();
    let t1_path = tampered1.path().to_path_buf();
    remove_tree_force(&t1_path.join(".git")).unwrap();
    fs::write(
        t1_path.join(".git"),
        format!("gitdir: {}\n", env.repo_root.join(".git").display()),
    )
    .unwrap();

    let commit_err = tampered1.commit(&opts).await.unwrap_err();
    assert_eq!(commit_err.code, WorkspaceErrorCode::TamperDetected);
    let release_err = tampered1
        .release(ReleaseOptions::default())
        .await
        .unwrap_err();
    assert_eq!(release_err.code, WorkspaceErrorCode::TamperDetected);

    // Tamper test 2 (Unix): replace `.git` with a symlink pointing outside.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let tampered2 = GitWorkspace::checkout(
            env.config(),
            CheckoutRequest::private(Some(env.commit1.clone())),
        )
        .await
        .unwrap();
        let t2_path = tampered2.path().to_path_buf();
        remove_tree_force(&t2_path.join(".git")).unwrap();
        symlink(env.repo_root.join(".git"), t2_path.join(".git")).unwrap();

        let err = tampered2
            .release(ReleaseOptions::default())
            .await
            .unwrap_err();
        assert_eq!(err.code, WorkspaceErrorCode::TamperDetected);
    }

    // Tamper test 3: inject objects/info/alternates.
    let tampered3 = GitWorkspace::checkout(
        env.config(),
        CheckoutRequest::private(Some(env.commit1.clone())),
    )
    .await
    .unwrap();
    let alt_path = tampered3.path().join(".git/objects/info/alternates");
    fs::create_dir_all(alt_path.parent().unwrap()).unwrap();
    fs::write(&alt_path, "/tmp/evil\n").unwrap();
    let err = tampered3
        .release(ReleaseOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.code, WorkspaceErrorCode::TamperDetected);
}

#[tokio::test]
async fn cow_seed_cache_promotion_hydration_independence_and_sanitization() {
    let env = TestEnv::new("seed");

    // 1. First checkout misses cache (seed_key computed, seed_hit=false).
    let lease1 = GitWorkspace::checkout(env.config_with_seed(), CheckoutRequest::detached(None))
        .await
        .unwrap();
    let seed_key = lease1
        .info()
        .seed_key
        .clone()
        .expect("seed_key should be computed from package-lock.json");
    assert!(!lease1.info().seed_hit);

    // Populate node_modules with normal files, internal symlink, escaping symlink, and setuid file.
    let nm1 = lease1.path().join("node_modules");
    fs::create_dir_all(nm1.join("pkg")).unwrap();
    fs::create_dir_all(nm1.join(".bin")).unwrap();
    fs::write(nm1.join("pkg/index.js"), "module.exports = 42;\n").unwrap();
    let cli_file = nm1.join("pkg/cli.sh");
    fs::write(&cli_file, "#!/bin/sh\necho ok\n").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        fs::set_permissions(&cli_file, fs::Permissions::from_mode(0o4755)).unwrap();
        symlink("../pkg/cli.sh", nm1.join(".bin/cli")).unwrap();
        symlink(&env.repo_root, nm1.join("escape-to-repo")).unwrap();
    }

    // Promote seed during release.
    lease1
        .release(ReleaseOptions {
            promote_seed: true,
            remove_branch_worktree: false,
        })
        .await
        .unwrap();

    // 2. Second checkout hits the CoW seed cache!
    let lease2 = GitWorkspace::checkout(env.config_with_seed(), CheckoutRequest::detached(None))
        .await
        .unwrap();
    assert!(lease2.info().seed_hit);
    assert_eq!(lease2.info().seed_key.as_deref(), Some(seed_key.as_str()));

    let nm2 = lease2.path().join("node_modules");
    assert_eq!(
        fs::read_to_string(nm2.join("pkg/index.js")).unwrap(),
        "module.exports = 42;\n"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Internal symlink preserved, escaping symlink stripped, setuid bit stripped.
        assert!(fs::symlink_metadata(nm2.join(".bin/cli")).is_ok());
        assert!(fs::symlink_metadata(nm2.join("escape-to-repo")).is_err());
        let mode = fs::symlink_metadata(nm2.join("pkg/cli.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o755);
    }

    // Mutate hydrated file in lease2 and verify cache & lease3 remain completely independent.
    fs::write(nm2.join("pkg/index.js"), "mutated in lease2\n").unwrap();

    let lease3 = GitWorkspace::checkout(env.config_with_seed(), CheckoutRequest::detached(None))
        .await
        .unwrap();
    assert!(lease3.info().seed_hit);
    assert_eq!(
        fs::read_to_string(lease3.path().join("node_modules/pkg/index.js")).unwrap(),
        "module.exports = 42;\n"
    );

    // 3. Disabling use_seed skips hydration even when cache is warm.
    let mut no_seed_req = CheckoutRequest::detached(None);
    no_seed_req.use_seed = false;
    let lease4 = GitWorkspace::checkout(env.config_with_seed(), no_seed_req)
        .await
        .unwrap();
    assert!(!lease4.info().seed_hit);
    assert_eq!(lease4.info().seed_key, None);
    assert!(!lease4.path().join("node_modules").exists());

    lease2.release(ReleaseOptions::default()).await.unwrap();
    lease3.release(ReleaseOptions::default()).await.unwrap();
    lease4.release(ReleaseOptions::default()).await.unwrap();
}

#[tokio::test]
async fn prune_preserves_active_and_branch_worktrees_and_cleans_orphans() {
    let env = TestEnv::new("prune");

    // Seed the cache first so we can verify remove_seeds behavior.
    let seed_lease =
        GitWorkspace::checkout(env.config_with_seed(), CheckoutRequest::detached(None))
            .await
            .unwrap();
    fs::create_dir_all(seed_lease.path().join("node_modules/a")).unwrap();
    fs::write(seed_lease.path().join("node_modules/a/x.txt"), "x").unwrap();
    seed_lease
        .release(ReleaseOptions {
            promote_seed: true,
            remove_branch_worktree: false,
        })
        .await
        .unwrap();

    // Active detached lease.
    let active_lease =
        GitWorkspace::checkout(env.config_with_seed(), CheckoutRequest::detached(None))
            .await
            .unwrap();
    let active_path = active_lease.path().to_path_buf();

    // Simulate hard crashes (forgotten leases) for detached and private checkouts.
    let orphan_detached =
        GitWorkspace::checkout(env.config_with_seed(), CheckoutRequest::detached(None))
            .await
            .unwrap();
    let orphan_detached_path = orphan_detached.path().to_path_buf();
    std::mem::forget(orphan_detached);

    let orphan_private =
        GitWorkspace::checkout(env.config_with_seed(), CheckoutRequest::private(None))
            .await
            .unwrap();
    let orphan_private_path = orphan_private.path().to_path_buf();
    std::mem::forget(orphan_private);

    // Persistent branch worktree kept on disk.
    let branch_lease = GitWorkspace::checkout(
        env.config_with_seed(),
        CheckoutRequest::branch("feat/keep-me", None, false),
    )
    .await
    .unwrap();
    let branch_path = branch_lease.path().to_path_buf();
    branch_lease
        .release(ReleaseOptions::default())
        .await
        .unwrap();

    // Unrelated user directory inside worktrees_dir must never be pruned.
    let user_dir = env.worktrees_dir.join("user-custom-dir");
    fs::create_dir_all(&user_dir).unwrap();
    fs::write(user_dir.join("notes.txt"), "keep").unwrap();

    // First prune: default options preserve active, branch, user dir, and seeds.
    let res1 = GitWorkspace::prune(
        &env.config_with_seed(),
        &PruneOptions {
            include_branches: false,
            remove_seeds: false,
            active_paths: vec![active_path.clone()],
        },
    )
    .await
    .unwrap();

    assert!(res1.removed_paths.contains(&orphan_detached_path));
    assert!(res1.removed_paths.contains(&orphan_private_path));
    assert!(!res1.removed_paths.contains(&active_path));
    assert!(!res1.removed_paths.contains(&branch_path));
    assert_eq!(res1.removed_seeds, Vec::<PathBuf>::new());

    assert!(!orphan_detached_path.exists());
    assert!(!orphan_private_path.exists());
    assert!(active_path.exists());
    assert!(branch_path.exists());
    assert!(user_dir.exists());

    // Release active lease, then prune with include_branches=true and remove_seeds=true.
    active_lease
        .release(ReleaseOptions::default())
        .await
        .unwrap();

    let res2 = GitWorkspace::prune(
        &env.config_with_seed(),
        &PruneOptions {
            include_branches: true,
            remove_seeds: true,
            active_paths: Vec::new(),
        },
    )
    .await
    .unwrap();

    assert!(res2.removed_paths.contains(&branch_path));
    assert!(!branch_path.exists());
    assert_eq!(res2.removed_seeds.len(), 1);
    assert!(
        user_dir.exists(),
        "unrelated user directory must remain untouched"
    );
}

#[tokio::test]
async fn security_guards_reject_flag_injection_and_path_escapes() {
    let env = TestEnv::new("security");

    // Flag injection via base_ref / commit_ref / branch_name.
    let err = GitWorkspace::checkout(
        env.config(),
        CheckoutRequest::detached(Some("--upload-pack=evil".to_string())),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, WorkspaceErrorCode::InvalidRef);

    let err = GitWorkspace::checkout(
        env.config(),
        CheckoutRequest::private(Some("-evil".to_string())),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, WorkspaceErrorCode::InvalidRef);

    let err = GitWorkspace::checkout(
        env.config(),
        CheckoutRequest::branch("-bad-branch", None, false),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, WorkspaceErrorCode::InvalidRef);

    // Path escape via worktree_path.
    let mut esc_req = CheckoutRequest::detached(None);
    esc_req.worktree_path = Some(env.root.join("outside-worktrees"));
    let err = GitWorkspace::checkout(env.config(), esc_req)
        .await
        .unwrap_err();
    assert_eq!(err.code, WorkspaceErrorCode::PolicyViolation);

    let mut rel_esc = CheckoutRequest::detached(None);
    rel_esc.worktree_path = Some(PathBuf::from("../escape"));
    let err = GitWorkspace::checkout(env.config(), rel_esc)
        .await
        .unwrap_err();
    assert_eq!(err.code, WorkspaceErrorCode::PolicyViolation);

    // Path escape via exclude_paths during commit.
    let lease = GitWorkspace::checkout(env.config(), CheckoutRequest::detached(None))
        .await
        .unwrap();
    let mut bad_commit = CommitOptions::new("msg");
    bad_commit.exclude_paths = vec!["../outside.txt".to_string()];
    let err = lease.commit(&bad_commit).await.unwrap_err();
    assert_eq!(err.code, WorkspaceErrorCode::PolicyViolation);
    lease.release(ReleaseOptions::default()).await.unwrap();
}

#[tokio::test]
async fn cross_process_async_file_lock_mutual_exclusion_and_cancellation() {
    let dir = std::env::temp_dir().join(format!("cadre-xproc-lock-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("shared.lock");

    // Spawn a second OS process (this same test binary invoking the ignored helper)
    // that acquires `AsyncFileLock` and holds it until stdin closes.
    let exe = std::env::current_exe().expect("current test exe");
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "cross_process_lock_holder_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("CADRE_TEST_LOCK_PATH", &lock_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn helper process");

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read helper stdout");
        assert!(n > 0, "helper exited before reporting LOCKED");
        if line.trim() == "LOCKED" {
            break;
        }
    }

    // While child holds OS advisory lock, parent try_acquire must return None.
    assert!(
        AsyncFileLock::try_acquire(&lock_path)
            .await
            .unwrap()
            .is_none(),
        "lock must be held exclusively by child process"
    );

    // Timeout while held by child process.
    let timeout_err = AsyncFileLock::acquire(&lock_path, Some(Duration::from_millis(60)), None)
        .await
        .unwrap_err();
    assert_eq!(timeout_err.code, WorkspaceErrorCode::LockTimeout);

    // Cancellation while held by child process.
    let token = CancellationToken::new();
    let cancel_trigger = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel_trigger.cancel();
    });
    let cancel_err = AsyncFileLock::acquire(&lock_path, Some(Duration::from_secs(5)), Some(&token))
        .await
        .unwrap_err();
    assert_eq!(cancel_err.code, WorkspaceErrorCode::Cancelled);

    // Signal child to release and exit by closing its stdin.
    drop(child.stdin.take());
    let status = child.wait().expect("wait helper");
    assert!(status.success(), "helper exited with {status}");

    // Parent can now acquire the lock cleanly.
    let parent_lock = AsyncFileLock::acquire(&lock_path, Some(Duration::from_secs(2)), None)
        .await
        .expect("parent should acquire lock after child exits");
    parent_lock.unlock().unwrap();

    let _ = remove_tree_force(&dir);
}

#[test]
#[ignore = "helper subprocess invoked by cross_process_async_file_lock_mutual_exclusion_and_cancellation"]
fn cross_process_lock_holder_helper() {
    let lock_path = std::env::var("CADRE_TEST_LOCK_PATH").expect("CADRE_TEST_LOCK_PATH set");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let _lock = AsyncFileLock::acquire(&lock_path, Some(Duration::from_secs(5)), None)
            .await
            .expect("helper acquire lock");
        let mut out = std::io::stdout().lock();
        writeln!(out, "LOCKED").unwrap();
        out.flush().unwrap();

        // Hold lock until parent closes stdin.
        let mut buf = String::new();
        let _ = std::io::stdin().read_line(&mut buf);
    });
}

#[test]
fn all_public_wire_schemas_serialize_to_valid_json_schema() {
    let schemas = [
        (
            "WorkspaceConfig",
            serde_json::to_value(schema_for!(WorkspaceConfig)).unwrap(),
        ),
        (
            "SeedConfig",
            serde_json::to_value(schema_for!(SeedConfig)).unwrap(),
        ),
        (
            "CheckoutRequest",
            serde_json::to_value(schema_for!(CheckoutRequest)).unwrap(),
        ),
        (
            "CheckoutMode",
            serde_json::to_value(schema_for!(CheckoutMode)).unwrap(),
        ),
        (
            "CheckoutModeKind",
            serde_json::to_value(schema_for!(CheckoutModeKind)).unwrap(),
        ),
        (
            "WorkspaceLeaseInfo",
            serde_json::to_value(schema_for!(WorkspaceLeaseInfo)).unwrap(),
        ),
        (
            "CommitOptions",
            serde_json::to_value(schema_for!(CommitOptions)).unwrap(),
        ),
        (
            "CommitResult",
            serde_json::to_value(schema_for!(CommitResult)).unwrap(),
        ),
        (
            "ReleaseOptions",
            serde_json::to_value(schema_for!(ReleaseOptions)).unwrap(),
        ),
        (
            "PruneOptions",
            serde_json::to_value(schema_for!(PruneOptions)).unwrap(),
        ),
        (
            "PruneResult",
            serde_json::to_value(schema_for!(PruneResult)).unwrap(),
        ),
        (
            "WorkspaceError",
            serde_json::to_value(schema_for!(WorkspaceError)).unwrap(),
        ),
        (
            "WorkspaceErrorCode",
            serde_json::to_value(schema_for!(WorkspaceErrorCode)).unwrap(),
        ),
    ];

    for (name, schema) in schemas {
        assert!(
            schema.is_object(),
            "{name} JSON schema must be a JSON object"
        );
        assert!(
            schema.get("$schema").is_some(),
            "{name} JSON schema must include $schema metadata"
        );
    }
}
