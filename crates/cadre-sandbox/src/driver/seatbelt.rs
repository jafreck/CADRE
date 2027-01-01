use std::fmt::Write as _;
use std::path::Path;

#[cfg(target_os = "macos")]
use tokio::process::Command;
#[cfg(target_os = "macos")]
use tokio_util::sync::CancellationToken;

use crate::driver::DriverInvocation;
use crate::error::{Result, SandboxError};
#[cfg(target_os = "macos")]
use crate::process::ConfinedChild;
#[cfg(target_os = "macos")]
use crate::scratch::InvocationScratch;
use crate::types::NetworkMode;

/// macOS OS runtime read-only directory subpaths required for dyld and POSIX utilities.
/// User home directories and user toolchains are never included here.
const MACOS_OS_READ_SUBPATHS: &[&str] = &[
    "/System",
    "/usr/lib",
    "/usr/bin",
    "/usr/sbin",
    "/usr/share",
    "/usr/libexec",
    "/bin",
    "/sbin",
    "/Library/Apple",
    "/Library/Preferences",
    "/Library/Frameworks",
    "/dev",
    "/private/etc",
    "/private/var/db",
    "/private/var/select",
    "/private/var/run",
];

/// macOS literal paths needed for symlink traversal (`/etc`, `/var`, `/tmp`).
const MACOS_OS_READ_LITERALS: &[&str] = &[
    "/",
    "/etc",
    "/var",
    "/tmp",
    "/private",
    "/private/var",
    "/private/tmp",
];

/// Escapes a string for safe inclusion inside an SBPL double-quoted literal.
///
/// Rejects NUL and newline characters so paths cannot break out of a string form
/// and inject arbitrary Seatbelt directives.
pub fn escape_sbpl_string(input: &str) -> Result<String> {
    if input.contains('\0') || input.contains('\n') || input.contains('\r') {
        return Err(SandboxError::invalid_path(format!(
            "path contains forbidden control character for Seatbelt SBPL: {input:?}"
        )));
    }
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    Ok(out)
}

/// Generates a deny-default macOS Seatbelt SBPL profile for `invocation`.
///
/// Seatbelt evaluates rules with last-match-wins semantics:
/// 1. `(deny default)`
/// 2. OS runtime reads + `read_roots`
/// 3. `write_roots` + `scratch_root`
/// 4. `deny_write_roots` (explicitly overrides enclosing `write_roots`)
/// 5. Network allow/deny
///
/// Compiled on all platforms for cross-platform unit testing.
pub fn build_seatbelt_profile(
    invocation: &DriverInvocation,
    scratch_root: &Path,
) -> Result<String> {
    let mut sbpl = String::with_capacity(2048);

    sbpl.push_str("(version 1)\n");
    sbpl.push_str("(deny default)\n\n");

    // Process execution, signals within the sandbox, sysctl, and Mach lookups needed by dyld/libc.
    sbpl.push_str("(allow process-exec)\n");
    sbpl.push_str("(allow process-fork)\n");
    sbpl.push_str("(allow signal (target same-sandbox))\n");
    sbpl.push_str("(allow sysctl-read)\n");
    sbpl.push_str("(allow mach-lookup)\n");
    sbpl.push_str("(allow ipc-posix-shm-read-data)\n");
    sbpl.push_str("(allow pseudo-tty)\n");
    sbpl.push_str("(allow file-ioctl)\n");
    sbpl.push_str("(allow file-read-metadata)\n\n");

    // OS runtime read-only internals.
    sbpl.push_str("(allow file-read*\n");
    for subpath in MACOS_OS_READ_SUBPATHS {
        let escaped = escape_sbpl_string(subpath)?;
        let _ = writeln!(sbpl, "  (subpath \"{escaped}\")");
    }
    for literal in MACOS_OS_READ_LITERALS {
        let escaped = escape_sbpl_string(literal)?;
        let _ = writeln!(sbpl, "  (literal \"{escaped}\")");
    }
    sbpl.push_str(")\n");

    // Standard character devices writable by POSIX tools (e.g. `> /dev/null`).
    sbpl.push_str("(allow file-write-data\n");
    sbpl.push_str("  (literal \"/dev/null\")\n");
    sbpl.push_str("  (literal \"/dev/zero\")\n");
    sbpl.push_str("  (literal \"/dev/tty\")\n");
    sbpl.push_str("  (literal \"/dev/dtracehelper\")\n");
    sbpl.push_str("  (subpath \"/dev/fd\")\n");
    sbpl.push_str(")\n\n");

    // Explicit read roots.
    if !invocation.fs_policy.read_roots.is_empty() {
        sbpl.push_str("(allow file-read*\n");
        for root in &invocation.fs_policy.read_roots {
            let escaped = escape_sbpl_string(&root.to_string_lossy())?;
            let _ = writeln!(sbpl, "  (subpath \"{escaped}\")");
        }
        sbpl.push_str(")\n");
    }

    // Explicit write roots + per-invocation scratch root.
    sbpl.push_str("(allow file-read* file-write*\n");
    for root in &invocation.fs_policy.write_roots {
        let escaped = escape_sbpl_string(&root.to_string_lossy())?;
        let _ = writeln!(sbpl, "  (subpath \"{escaped}\")");
    }
    let scratch_escaped = escape_sbpl_string(&scratch_root.to_string_lossy())?;
    let _ = writeln!(sbpl, "  (subpath \"{scratch_escaped}\")");
    sbpl.push_str(")\n");

    // Deny-write roots MUST appear after write_roots (Seatbelt last-match-wins).
    if !invocation.fs_policy.deny_write_roots.is_empty() {
        sbpl.push_str("(deny file-write*\n");
        for deny in &invocation.fs_policy.deny_write_roots {
            let escaped = escape_sbpl_string(&deny.to_string_lossy())?;
            let _ = writeln!(sbpl, "  (subpath \"{escaped}\")");
        }
        sbpl.push_str(")\n");
    }

    // Network rule.
    match invocation.network {
        NetworkMode::Online => sbpl.push_str("\n(allow network*)\n"),
        NetworkMode::None => sbpl.push_str("\n(deny network*)\n"),
    }

    Ok(sbpl)
}

#[cfg(target_os = "macos")]
pub(crate) fn spawn_seatbelt(
    invocation: &DriverInvocation,
    scratch: InvocationScratch,
    cancel: CancellationToken,
) -> Result<ConfinedChild> {
    let profile = build_seatbelt_profile(invocation, scratch.root())?;

    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-p")
        .arg(profile)
        .arg("--")
        .arg(&invocation.command)
        .args(&invocation.args);
    cmd.current_dir(&invocation.cwd);
    cmd.env_clear();
    cmd.envs(&invocation.env);

    ConfinedChild::spawn_tokio_command(
        &mut cmd,
        invocation.pipe_stdin,
        scratch,
        None,
        cancel,
        invocation.timeout_policy,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::*;
    use crate::policy::ResolvedFsPolicy;
    use crate::types::TimeoutPolicy;

    #[test]
    fn sbpl_escaping_prevents_quote_and_newline_injection() {
        assert_eq!(
            escape_sbpl_string(r#"/tmp/a "quoted" \path"#).unwrap(),
            r#"/tmp/a \"quoted\" \\path"#
        );
        assert!(escape_sbpl_string("/tmp/bad\n(allow default)").is_err());
        assert!(escape_sbpl_string("/tmp/bad\r(allow default)").is_err());
        assert!(escape_sbpl_string("/tmp/bad\0null").is_err());
    }

    #[test]
    fn seatbelt_profile_orders_deny_write_after_write_and_toggles_network() {
        let inv = DriverInvocation {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "true".to_string()],
            cwd: PathBuf::from("/private/tmp/work"),
            env: BTreeMap::new(),
            fs_policy: ResolvedFsPolicy {
                read_roots: vec![PathBuf::from("/private/tmp/ro")],
                write_roots: vec![PathBuf::from("/private/tmp/work")],
                deny_write_roots: vec![PathBuf::from("/private/tmp/work/.git")],
            },
            network: NetworkMode::None,
            pipe_stdin: false,
            timeout_policy: TimeoutPolicy::default(),
        };

        let profile =
            build_seatbelt_profile(&inv, Path::new("/private/tmp/scratch/inv-1")).unwrap();
        assert!(profile.starts_with("(version 1)\n(deny default)"));
        assert!(profile.contains("(deny network*)"));
        assert!(!profile.contains("(allow network*)"));

        let write_pos = profile
            .find("(allow file-read* file-write*")
            .expect("write block");
        let deny_pos = profile.find("(deny file-write*").expect("deny block");
        assert!(deny_pos > write_pos, "deny must come after allow in SBPL");

        // Ensure no hardcoded user home directories appear in the profile.
        assert!(!profile.contains("/Users"));
        assert!(!profile.contains("/opt/homebrew"));
    }

    #[test]
    fn seatbelt_online_allows_network() {
        let inv = DriverInvocation {
            command: "/bin/sh".to_string(),
            args: vec![],
            cwd: PathBuf::from("/private/tmp/work"),
            env: BTreeMap::new(),
            fs_policy: ResolvedFsPolicy {
                read_roots: vec![],
                write_roots: vec![],
                deny_write_roots: vec![],
            },
            network: NetworkMode::Online,
            pipe_stdin: false,
            timeout_policy: TimeoutPolicy::default(),
        };

        let profile =
            build_seatbelt_profile(&inv, Path::new("/private/tmp/scratch/inv-1")).unwrap();
        assert!(profile.contains("(allow network*)"));
    }
}
