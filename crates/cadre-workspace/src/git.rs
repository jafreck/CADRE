//! Safe `git` CLI runner, argument/ref validation, and `.git` tamper detection.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use cadre_sandbox::{
    canonicalize_existing, canonicalize_or_normalize, path_is_within, validate_relative_subpath,
};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::error::{Result, WorkspaceError};

/// Git environment variables that must be stripped so parent repo hooks or outer
/// worktrees cannot silently redirect our git invocations.
const STRIPPED_GIT_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_SUPER_PREFIX",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
];

const MAX_GIT_POINTER_FILE_BYTES: u64 = 4096;

/// Output captured from a `git` CLI invocation.
#[derive(Debug, Clone)]
pub struct GitOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Entry parsed from `git worktree list --porcelain -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
}

/// Isolated `git` command runner with scrubbed git environment variables.
#[derive(Debug, Clone)]
pub struct GitRunner {
    git_bin: PathBuf,
}

impl GitRunner {
    pub fn new(git_executable: Option<PathBuf>) -> Self {
        Self {
            git_bin: git_executable.unwrap_or_else(|| PathBuf::from("git")),
        }
    }

    pub fn executable(&self) -> &Path {
        &self.git_bin
    }

    /// Runs `git` in `cwd` with `args`, optional extra env vars, and optional stdin bytes.
    pub async fn run(
        &self,
        cwd: &Path,
        args: &[String],
        extra_env: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
    ) -> Result<GitOutput> {
        for arg in args {
            if arg.contains('\0') {
                return Err(WorkspaceError::invalid_config(
                    "git argument contains embedded NUL byte",
                ));
            }
        }

        let mut cmd = Command::new(&self.git_bin);
        cmd.current_dir(cwd)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin_bytes.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });

        for var in STRIPPED_GIT_ENV_VARS {
            cmd.env_remove(var);
        }
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|err| {
            WorkspaceError::git_failed(format!(
                "failed to spawn git ({}): {err}",
                self.git_bin.display()
            ))
        })?;

        if let Some(input) = stdin_bytes
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin
                .write_all(input)
                .await
                .map_err(|err| WorkspaceError::io("failed to write stdin to git process", &err))?;
            drop(stdin);
        }

        let output = child
            .wait_with_output()
            .await
            .map_err(|err| WorkspaceError::io("failed to wait for git process", &err))?;

        Ok(GitOutput {
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    /// Runs `git` and returns trimmed stdout, or a structured `GitFailed` error on non-zero exit.
    pub async fn run_ok(
        &self,
        cwd: &Path,
        args: &[String],
        extra_env: &[(&str, &str)],
        stdin_bytes: Option<&[u8]>,
    ) -> Result<String> {
        let out = self.run(cwd, args, extra_env, stdin_bytes).await?;
        if out.exit_code == Some(0) {
            Ok(out.stdout.trim().to_string())
        } else {
            Err(git_command_error(args, &out))
        }
    }

    /// Verifies that `repo_root` is a valid Git repository and returns its canonical
    /// root path and canonical common `.git` directory.
    pub async fn verify_repo_root(&self, repo_root: &Path) -> Result<(PathBuf, PathBuf)> {
        let canon_repo = canonicalize_existing(repo_root)?;
        if !canon_repo.is_dir() {
            return Err(WorkspaceError::invalid_path(format!(
                "repo_root is not a directory: {}",
                canon_repo.display()
            )));
        }

        let raw_common = self
            .run_ok(
                &canon_repo,
                &s_args(&["rev-parse", "--git-common-dir"]),
                &[],
                None,
            )
            .await
            .map_err(|err| {
                WorkspaceError::invalid_config(format!(
                    "repo_root is not a valid git repository ({}): {}",
                    canon_repo.display(),
                    err.message
                ))
            })?;

        let common_path = PathBuf::from(&raw_common);
        let common_abs = if common_path.is_absolute() {
            common_path
        } else {
            canon_repo.join(common_path)
        };
        let canon_common = canonicalize_existing(&common_abs)?;
        Ok((canon_repo, canon_common))
    }

    /// Resolves `ref_name` to a verified full hex commit SHA.
    pub async fn rev_parse_commit(&self, cwd: &Path, ref_name: &str) -> Result<String> {
        validate_commit_ref(ref_name, "commit ref")?;
        let spec = format!("{ref_name}^{{commit}}");
        let sha = self
            .run_ok(
                cwd,
                &s_args(&["rev-parse", "--verify", "--end-of-options", &spec]),
                &[],
                None,
            )
            .await
            .map_err(|err| {
                WorkspaceError::not_found(format!(
                    "failed to resolve commit ref '{ref_name}': {}",
                    err.message
                ))
            })?;

        if !is_valid_commit_sha(&sha) {
            return Err(WorkspaceError::git_failed(format!(
                "git rev-parse returned invalid commit SHA for '{ref_name}': {sha}"
            )));
        }
        Ok(sha)
    }

    /// Returns `true` if `refs/heads/<branch_name>` exists in `repo_root`.
    pub async fn branch_exists(&self, repo_root: &Path, branch_name: &str) -> Result<bool> {
        validate_branch_name(branch_name)?;
        let full_ref = format!("refs/heads/{branch_name}");
        let out = self
            .run(
                repo_root,
                &s_args(&["show-ref", "--verify", "--quiet", "--", &full_ref]),
                &[],
                None,
            )
            .await?;
        match out.exit_code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(git_command_error(&["show-ref", &full_ref], &out)),
        }
    }

    /// Lists all registered git worktrees for `repo_root` via `git worktree list --porcelain -z`.
    pub async fn list_worktrees(&self, repo_root: &Path) -> Result<Vec<RegisteredWorktree>> {
        let out = self
            .run(
                repo_root,
                &s_args(&["worktree", "list", "--porcelain", "-z"]),
                &[],
                None,
            )
            .await?;
        if out.exit_code != Some(0) {
            return Err(git_command_error(&["worktree", "list"], &out));
        }

        let mut worktrees = Vec::new();
        let mut current: Option<RegisteredWorktree> = None;

        for token in out.stdout.split('\0') {
            if token.is_empty() {
                if let Some(wt) = current.take() {
                    worktrees.push(wt);
                }
                continue;
            }
            if let Some(raw_path) = token.strip_prefix("worktree ") {
                if let Some(wt) = current.take() {
                    worktrees.push(wt);
                }
                let resolved = canonicalize_or_normalize(Path::new(raw_path))
                    .unwrap_or_else(|_| PathBuf::from(raw_path));
                current = Some(RegisteredWorktree {
                    path: resolved,
                    branch: None,
                    detached: false,
                    bare: false,
                });
            } else if let Some(wt) = current.as_mut() {
                if let Some(raw_ref) = token.strip_prefix("branch ") {
                    wt.branch = Some(
                        raw_ref
                            .strip_prefix("refs/heads/")
                            .unwrap_or(raw_ref)
                            .to_string(),
                    );
                } else if token == "detached" {
                    wt.detached = true;
                } else if token == "bare" {
                    wt.bare = true;
                }
            }
        }
        if let Some(wt) = current {
            worktrees.push(wt);
        }

        Ok(worktrees)
    }

    /// Verifies that an isolated `Private` checkout still owns a genuine, untampered `.git`
    /// directory with no shared `commondir`, no `alternates`, and no symlink redirections.
    pub async fn verify_private_git_dir(&self, workspace_path: &Path) -> Result<()> {
        let ws_meta = fs::symlink_metadata(workspace_path).map_err(|err| {
            WorkspaceError::tamper_detected(format!(
                "private workspace path missing or unreadable ({}): {err}",
                workspace_path.display()
            ))
        })?;
        if ws_meta.file_type().is_symlink() || !ws_meta.is_dir() {
            return Err(WorkspaceError::tamper_detected(format!(
                "private workspace path is not a genuine directory: {}",
                workspace_path.display()
            )));
        }

        let canon_ws = canonicalize_existing(workspace_path)?;
        let dot_git = canon_ws.join(".git");
        let git_meta = fs::symlink_metadata(&dot_git).map_err(|err| {
            WorkspaceError::tamper_detected(format!(
                "private workspace .git is missing ({}): {err}",
                dot_git.display()
            ))
        })?;

        if git_meta.file_type().is_symlink() {
            return Err(WorkspaceError::tamper_detected(format!(
                "private workspace .git was replaced with a symlink: {}",
                dot_git.display()
            )));
        }
        if !git_meta.is_dir() {
            return Err(WorkspaceError::tamper_detected(format!(
                "private workspace .git must be a directory, not a file pointer: {}",
                dot_git.display()
            )));
        }

        if fs::symlink_metadata(dot_git.join("commondir")).is_ok() {
            return Err(WorkspaceError::tamper_detected(
                "private workspace .git contains an unexpected commondir pointer",
            ));
        }
        if fs::symlink_metadata(dot_git.join("objects/info/alternates")).is_ok() {
            return Err(WorkspaceError::tamper_detected(
                "private workspace .git contains an unexpected objects/info/alternates file",
            ));
        }

        let head_path = dot_git.join("HEAD");
        let head_meta = fs::symlink_metadata(&head_path).map_err(|err| {
            WorkspaceError::tamper_detected(format!(
                "private workspace .git/HEAD is missing ({}): {err}",
                head_path.display()
            ))
        })?;
        if head_meta.file_type().is_symlink() || !head_meta.is_file() {
            return Err(WorkspaceError::tamper_detected(
                "private workspace .git/HEAD is not a regular file",
            ));
        }

        let config_path = dot_git.join("config");
        if let Ok(cfg_meta) = fs::symlink_metadata(&config_path)
            && cfg_meta.file_type().is_symlink()
        {
            return Err(WorkspaceError::tamper_detected(
                "private workspace .git/config was replaced with a symlink",
            ));
        }

        let resolved_git_dir = self
            .run_ok(&canon_ws, &s_args(&["rev-parse", "--git-dir"]), &[], None)
            .await
            .map_err(|err| {
                WorkspaceError::tamper_detected(format!(
                    "private workspace git-dir validation failed: {}",
                    err.message
                ))
            })?;
        let resolved_common_dir = self
            .run_ok(
                &canon_ws,
                &s_args(&["rev-parse", "--git-common-dir"]),
                &[],
                None,
            )
            .await
            .map_err(|err| {
                WorkspaceError::tamper_detected(format!(
                    "private workspace git-common-dir validation failed: {}",
                    err.message
                ))
            })?;

        let canon_git_dir = resolve_git_output_path(&canon_ws, &resolved_git_dir)?;
        let canon_common_dir = resolve_git_output_path(&canon_ws, &resolved_common_dir)?;
        if canon_git_dir != dot_git || canon_common_dir != dot_git {
            return Err(WorkspaceError::tamper_detected(format!(
                "private workspace gitdir resolved outside isolated repo (gitdir={}, commondir={}, expected={})",
                canon_git_dir.display(),
                canon_common_dir.display(),
                dot_git.display()
            )));
        }

        Ok(())
    }
}

/// Verifies that a linked worktree's `.git` pointer file has not been replaced with a
/// symlink or redirected outside `<repo_common_git_dir>/worktrees`.
pub fn verify_worktree_git_entry(workspace_path: &Path, repo_common_git_dir: &Path) -> Result<()> {
    let dot_git = workspace_path.join(".git");
    let meta = fs::symlink_metadata(&dot_git).map_err(|err| {
        WorkspaceError::tamper_detected(format!(
            "worktree .git pointer is missing ({}): {err}",
            dot_git.display()
        ))
    })?;

    if meta.file_type().is_symlink() {
        return Err(WorkspaceError::tamper_detected(format!(
            "worktree .git pointer was replaced with a symlink: {}",
            dot_git.display()
        )));
    }
    if !meta.is_file() {
        return Err(WorkspaceError::tamper_detected(format!(
            "worktree .git entry must be a regular pointer file: {}",
            dot_git.display()
        )));
    }
    if meta.len() > MAX_GIT_POINTER_FILE_BYTES {
        return Err(WorkspaceError::tamper_detected(
            "worktree .git pointer file exceeds maximum allowed size",
        ));
    }

    let content = fs::read_to_string(&dot_git).map_err(|err| {
        WorkspaceError::tamper_detected(format!(
            "failed to read worktree .git pointer ({}): {err}",
            dot_git.display()
        ))
    })?;
    let raw_target = content
        .lines()
        .next()
        .and_then(|line| line.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            WorkspaceError::tamper_detected(format!(
                "worktree .git pointer is malformed: {}",
                dot_git.display()
            ))
        })?;

    let target_path = PathBuf::from(raw_target);
    let abs_target = if target_path.is_absolute() {
        target_path
    } else {
        workspace_path.join(target_path)
    };
    let resolved_target = canonicalize_or_normalize(&abs_target)?;
    let expected_parent = canonicalize_or_normalize(&repo_common_git_dir.join("worktrees"))?;
    if !path_is_within(&resolved_target, &expected_parent) || resolved_target == expected_parent {
        return Err(WorkspaceError::tamper_detected(format!(
            "worktree .git pointer resolves outside repository worktrees admin dir: {}",
            resolved_target.display()
        )));
    }

    Ok(())
}

/// Validates a commit ref/expression against flag injection, NUL bytes, and control chars.
pub fn validate_commit_ref(value: &str, label: &str) -> Result<()> {
    if value.is_empty() || value.trim().is_empty() {
        return Err(WorkspaceError::invalid_ref(format!(
            "{label} cannot be empty"
        )));
    }
    if value.starts_with('-') {
        return Err(WorkspaceError::invalid_ref(format!(
            "{label} must not start with '-': {value}"
        )));
    }
    if value
        .chars()
        .any(|c| c == '\0' || c.is_control() || c.is_whitespace())
    {
        return Err(WorkspaceError::invalid_ref(format!(
            "{label} contains forbidden control or whitespace characters: {value:?}"
        )));
    }
    Ok(())
}

/// Validates a Git branch name according to `git-check-ref-format` safety rules.
pub fn validate_branch_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "HEAD" || name == "@" {
        return Err(WorkspaceError::invalid_ref(format!(
            "invalid branch name: '{name}'"
        )));
    }
    if name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.starts_with('.')
        || name.ends_with('.')
        || name.contains("//")
        || name.contains("..")
        || name.contains("@{")
    {
        return Err(WorkspaceError::invalid_ref(format!(
            "unsafe or malformed branch name: '{name}'"
        )));
    }
    for ch in name.chars() {
        if ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '\0' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        {
            return Err(WorkspaceError::invalid_ref(format!(
                "branch name contains forbidden character '{ch}': '{name}'"
            )));
        }
    }
    for segment in name.split('/') {
        if segment.is_empty()
            || segment.starts_with('.')
            || Path::new(segment)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        {
            return Err(WorkspaceError::invalid_ref(format!(
                "branch name has invalid path segment '{segment}': '{name}'"
            )));
        }
    }
    Ok(())
}

/// Validates a caller-supplied lease identifier.
pub fn validate_lease_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 128 {
        return Err(WorkspaceError::invalid_config(
            "lease_id must be between 1 and 128 characters",
        ));
    }
    if id.contains("..") {
        return Err(WorkspaceError::invalid_config(
            "lease_id must not contain '..'",
        ));
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(WorkspaceError::invalid_config(format!(
            "lease_id must start with an ASCII alphanumeric character: '{id}'"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(WorkspaceError::invalid_config(format!(
            "lease_id contains forbidden characters: '{id}'"
        )));
    }
    Ok(())
}

/// Validates a commit message.
pub fn validate_commit_message(message: &str) -> Result<()> {
    if message.trim().is_empty() {
        return Err(WorkspaceError::invalid_config(
            "commit message cannot be empty",
        ));
    }
    if message.contains('\0') {
        return Err(WorkspaceError::invalid_config(
            "commit message contains embedded NUL byte",
        ));
    }
    Ok(())
}

/// Validates an optional commit author name or email override.
pub fn validate_author_field(value: &str, label: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(WorkspaceError::invalid_config(format!(
            "{label} cannot be empty"
        )));
    }
    if value.starts_with('-') || value.chars().any(|c| matches!(c, '\0' | '\r' | '\n')) {
        return Err(WorkspaceError::invalid_config(format!(
            "{label} contains forbidden characters"
        )));
    }
    Ok(())
}

/// Validates and normalizes a relative path for `CommitOptions::exclude_paths`.
pub fn validate_exclude_path(raw: &str) -> Result<String> {
    let rel = validate_relative_subpath(Path::new(raw))?;
    if matches!(rel.components().next(), Some(Component::Normal(first)) if first == ".git") {
        return Err(WorkspaceError::policy_violation(format!(
            "exclude_paths cannot target .git: {raw}"
        )));
    }
    let normalized = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    Ok(normalized)
}

/// Converts a filesystem path into a properly percent-encoded `file://` URL.
pub fn path_to_file_url(path: &Path) -> Result<String> {
    let canon = canonicalize_or_normalize(path)?;
    let raw = canon.to_string_lossy();

    #[cfg(windows)]
    let url_path = {
        let forward = raw.replace('\\', "/");
        if let Some(unc_rest) = forward.strip_prefix("//") {
            return Ok(format!(
                "file://{}",
                percent_encode_url_path(unc_rest, true)
            ));
        }
        format!("/{}", forward.trim_start_matches('/'))
    };

    #[cfg(not(windows))]
    let url_path = raw.into_owned();

    Ok(format!(
        "file://{}",
        percent_encode_url_path(&url_path, cfg!(windows))
    ))
}

fn percent_encode_url_path(input: &str, allow_drive_colon: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for (idx, &b) in input.as_bytes().iter().enumerate() {
        let is_unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/')
            || (allow_drive_colon && idx == 2 && b == b':');
        if is_unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn resolve_git_output_path(base: &Path, raw: &str) -> Result<PathBuf> {
    let p = PathBuf::from(raw);
    let abs = if p.is_absolute() { p } else { base.join(p) };
    canonicalize_existing(&abs).map_err(Into::into)
}

fn is_valid_commit_sha(s: &str) -> bool {
    (40..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn s_args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn git_command_error<S: AsRef<str>>(args: &[S], out: &GitOutput) -> WorkspaceError {
    let subcmd = args.first().map_or("git", AsRef::as_ref);
    let stderr = out.stderr.trim();
    let msg = if stderr.is_empty() {
        format!("git {subcmd} failed with exit code {:?}", out.exit_code)
    } else {
        format!("git {subcmd} failed: {stderr}")
    };
    WorkspaceError::git_failed(msg).with_details(serde_json::json!({
        "exitCode": out.exit_code,
        "stderr": stderr,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::WorkspaceErrorCode;

    #[test]
    fn ref_and_branch_validators_block_flag_injection() {
        assert!(validate_commit_ref("HEAD", "base_ref").is_ok());
        assert!(validate_commit_ref("HEAD~1", "base_ref").is_ok());
        assert!(validate_commit_ref("main", "base_ref").is_ok());
        assert_eq!(
            validate_commit_ref("--upload-pack=evil", "base_ref")
                .unwrap_err()
                .code,
            WorkspaceErrorCode::InvalidRef
        );
        assert_eq!(
            validate_commit_ref("main\n--evil", "base_ref")
                .unwrap_err()
                .code,
            WorkspaceErrorCode::InvalidRef
        );

        assert!(validate_branch_name("feat/workspace-v1").is_ok());
        assert!(validate_branch_name("-bad").is_err());
        assert!(validate_branch_name("HEAD").is_err());
        assert!(validate_branch_name("a..b").is_err());
        assert!(validate_branch_name("a/.hidden").is_err());
        assert!(validate_branch_name("foo.lock").is_err());
        assert!(validate_branch_name("bad branch").is_err());
    }

    #[test]
    fn exclude_path_and_lease_id_validators_enforce_safety() {
        assert_eq!(validate_exclude_path("dist/out.js").unwrap(), "dist/out.js");
        assert_eq!(
            validate_exclude_path("./build/cache").unwrap(),
            "build/cache"
        );
        assert_eq!(
            validate_exclude_path("../outside").unwrap_err().code,
            WorkspaceErrorCode::PolicyViolation
        );
        assert_eq!(
            validate_exclude_path(".git/config").unwrap_err().code,
            WorkspaceErrorCode::PolicyViolation
        );

        assert!(validate_lease_id("lease-01_a.b").is_ok());
        assert!(validate_lease_id("-leading-dash").is_err());
        assert!(validate_lease_id("a/../b").is_err());
        assert!(validate_lease_id("").is_err());
    }

    #[test]
    fn percent_encode_url_path_encodes_spaces_and_specials() {
        assert_eq!(
            percent_encode_url_path("/tmp/my repo#1/a%b", false),
            "/tmp/my%20repo%231/a%25b"
        );
        assert_eq!(
            percent_encode_url_path("/C:/Users/My Repo", true),
            "/C:/Users/My%20Repo"
        );
    }
}
