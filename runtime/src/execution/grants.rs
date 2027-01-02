//! Authorize programs, paths and evidence independently of the launch mechanism.
#[cfg(target_os = "linux")]
#[path = "grants/linux.rs"]
mod linux;
use super::policy::valid_name;
use super::{Policy, Program, Sandbox, denied};
#[cfg(windows)]
pub(super) use crate::windows::path;
#[cfg(windows)]
use crate::windows::{canonical, identity, open};
#[cfg(target_os = "linux")]
use linux::open;
#[cfg(target_os = "linux")]
pub(super) use linux::{below, check_mount_aliases};
#[cfg(not(target_os = "linux"))]
use std::collections::HashSet;
use std::fs::{File, Metadata};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(not(target_os = "linux"))]
use std::path::Component;
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
fn canonical(name: &Path) -> io::Result<PathBuf> {
    if name.parent().is_none() || name.canonicalize()? != name {
        return Err(denied("expected canonical non-root path"));
    }
    Ok(name.into())
}

#[cfg(unix)]
fn identity(file: &File) -> io::Result<(u64, u64)> {
    let metadata = file.metadata()?;
    if metadata.is_file() && metadata.nlink() != 1 {
        return Err(denied("hard linked grant"));
    }
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(target_os = "macos")]
pub(super) fn path(file: &File) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::OsStr::from_bytes(rustix::fs::getpath(file)?.as_bytes()).into())
}

#[cfg(target_os = "macos")]
fn open(name: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, openat};
    let mut file = File::open("/")?;
    for part in canonical(name)?.components() {
        if let Component::Normal(name) = part {
            file = openat(
                &file,
                name,
                OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::RDONLY,
                Mode::empty(),
            )?
            .into();
        }
    }
    Ok(file)
}

pub(super) fn pin(name: &Path, valid: fn(&Metadata) -> bool) -> io::Result<File> {
    let file = open(name)?;
    identity(&file)?;
    if !valid(&file.metadata()?) {
        return Err(denied("invalid grant type"));
    }
    Ok(file)
}

pub(super) fn private_directory(name: &Path) -> io::Result<File> {
    let dir = pin(name, Metadata::is_dir)?;
    #[cfg(unix)]
    {
        let meta = dir.metadata()?;
        if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != 0o700 {
            return Err(denied("expected private log directory"));
        }
    }
    #[cfg(windows)]
    crate::windows::private(&dir)?;
    Ok(dir)
}

#[cfg(target_os = "linux")]
pub(super) fn selected(file: &File, _: &Path) -> io::Result<File> {
    // Bind the pinned descriptor even after a host rename.
    file.try_clone()
}

#[cfg(not(target_os = "linux"))]
pub(super) fn selected(file: &File, expected: &Path) -> io::Result<File> {
    // A fresh handle gives concurrent copies independent read offsets.
    let current = open(expected)?;
    if identity(file)? != identity(&current)? || path(file)? != canonical(expected)? {
        return Err(denied("grant changed"));
    }
    Ok(current)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn below(root: &File, relative: &Path) -> io::Result<File> {
    let mut name = path(root)?;
    for part in relative.components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(part) if !part.eq_ignore_ascii_case(".git") => name.push(part),
            _ => return Err(denied("invalid grant component")),
        }
    }
    let file = open(&name)?;
    if identity(&file)?.0 != identity(root)?.0 {
        return Err(denied("cross-device grant"));
    }
    Ok(file)
}

pub(super) fn validate_mounts(policy: &Policy) -> io::Result<()> {
    let mut reserved = Vec::<PathBuf>::new();
    let primary = std::iter::once(&policy.root).chain(&policy.tool);
    // Linux permits a tool within the workspace, but auxiliary grants must
    // remain separate from both and from all runtime mounts.
    #[cfg(target_os = "linux")]
    {
        reserved.extend(primary.cloned());
        reserved.extend(super::platform::RUNTIME.map(PathBuf::from));
    }
    let executables: std::collections::BTreeSet<_> =
        policy.tools.values().map(|tool| &tool.executable).collect();
    let grants = policy
        .transcript_directory
        .iter()
        .chain(&policy.command_directory)
        .chain(policy.inputs.values())
        .chain(policy.toolchains.values())
        .chain(executables);
    #[cfg(not(target_os = "linux"))]
    let grants = primary.chain(grants);
    for entry in grants {
        #[cfg(not(target_os = "linux"))]
        let name = canonical(entry)?;
        #[cfg(target_os = "linux")]
        let name = entry.clone();
        if reserved
            .iter()
            .any(|other| name.starts_with(other) || other.starts_with(&name))
            || name.iter().any(|part| {
                [".git", ".ssh", ".gnupg", ".aws", ".kube", ".docker"]
                    .iter()
                    .any(|bad| part.eq_ignore_ascii_case(bad))
            })
            || ["HOME", "USERPROFILE"]
                .iter()
                .filter_map(std::env::var_os)
                .any(|home| name == Path::new(&home))
        {
            return Err(denied("expected separate, non-sensitive grants"));
        }
        #[cfg(target_os = "linux")]
        if name.parent() == Some(Path::new("/"))
            || ["/dev", "/proc", "/sys", "/run", "/etc", "/boot"]
                .iter()
                .any(|system| name.starts_with(system))
        {
            return Err(denied("system directory grant"));
        }
        #[cfg(target_os = "macos")]
        if [
            "/System",
            "/usr",
            "/bin",
            "/sbin",
            "/dev",
            "/private/etc",
            "/private/var/run",
        ]
        .iter()
        .any(|system| name.starts_with(system) || Path::new(system).starts_with(&name))
        {
            return Err(denied("system directory grant"));
        }
        #[cfg(windows)]
        if name.starts_with(crate::windows::system()?.parent().unwrap()) {
            return Err(denied("system directory grant"));
        }
        reserved.push(name);
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn check_mount_aliases<'a>(files: impl Iterator<Item = &'a File>) -> io::Result<()> {
    let mut ids = HashSet::new();
    for file in files {
        if !ids.insert(identity(file)?) {
            return Err(denied("duplicate grant identity"));
        }
    }
    Ok(())
}

// GetSystemDirectoryW and callers can spell System32 with different casing.
// Rebuild the path from the trusted directory for both validation and launch.
#[cfg(any(windows, test))]
fn windows_program(system: &Path, exe: &Path) -> io::Result<PathBuf> {
    let matches = |candidate: &Path| {
        exe.iter()
            .map(|part| part.to_ascii_lowercase())
            .eq(candidate.iter().map(|part| part.to_ascii_lowercase()))
    };
    let powershell = system.join("WindowsPowerShell/v1.0/powershell.exe");
    if matches(&powershell) {
        return Ok(powershell);
    }
    if let Some(file) = exe.file_name().and_then(|s| s.to_str())
        && valid_name(file, b".+")
    {
        let candidate = system.join(file);
        if matches(&candidate) {
            return Ok(candidate);
        }
    }
    Err(denied("expected Windows system executable"))
}

impl Sandbox {
    pub(super) fn evidence(&self, id: &str) -> io::Result<[(File, &'static str); 2]> {
        let logs = self
            .command_logs
            .as_ref()
            .filter(|_| valid_name(id, b""))
            .ok_or_else(|| denied("invalid command evidence grant"))?;
        let logs = selected(logs, self.policy.command_directory.as_ref().unwrap())?;
        let dir = below(&logs, Path::new(&format!("{id}.command")))?;
        let stream = |name| {
            let file = below(&dir, Path::new(name))?;
            identity(&file)?;
            if !file.metadata()?.is_file() {
                return Err(denied("invalid evidence"));
            }
            Ok((file, name))
        };
        Ok([stream("stdout")?, stream("stderr")?])
    }

    pub(super) fn resolve_program(
        &self,
        program: &str,
        toolchains: &[String],
    ) -> io::Result<Program> {
        let selector = match program {
            "/tool" => Some(""),
            _ => program.strip_prefix("/tool/").filter(|s| !s.is_empty()),
        };
        let (resolved, metadata) = if let Some(name) = selector {
            let tool = self
                .policy
                .tools
                .get(name)
                .ok_or_else(|| denied("missing tool grant"))?;
            let file = selected(&self.tools[&tool.executable], &tool.executable)?;
            (Program::Tool(name.into()), file.metadata()?)
        } else if let Some((name, file)) = program
            .strip_prefix("/tools/")
            .and_then(|s| s.split_once("/bin/"))
        {
            if !toolchains.iter().any(|n| n == name) || !valid_name(file, b".+") {
                return Err(denied("expected selected toolchain executable"));
            }
            let dir = selected(&self.toolchains[name], &self.policy.toolchains[name])?;
            let metadata = below(&dir, &Path::new("bin").join(file))?.metadata()?;
            (
                Program::Path(format!("tools/{name}/bin/{file}").into()),
                metadata,
            )
        } else {
            let exe = PathBuf::from(program);
            #[cfg(target_os = "linux")]
            let allowed = exe.parent() == Some(Path::new("/usr/bin"));
            #[cfg(target_os = "macos")]
            let allowed = matches!(
                exe.parent().and_then(Path::to_str),
                Some("/bin" | "/usr/bin")
            );
            #[cfg(unix)]
            if !allowed
                || (!cfg!(target_os = "linux")
                    && !exe
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| valid_name(s, b".+")))
            {
                return Err(denied("expected OS executable or authorized tool"));
            }
            #[cfg(windows)]
            let exe = windows_program(&crate::windows::system()?, &exe)?;
            let metadata = exe.metadata()?;
            (Program::Path(exe), metadata)
        };
        #[cfg(unix)]
        let executable = metadata.mode() & 0o111 != 0;
        #[cfg(windows)]
        let executable = match &resolved {
            Program::Tool(name) => &self.policy.tools[name].executable,
            Program::Path(path) => path,
        }
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        if !metadata.is_file() || !executable {
            return Err(denied("not an executable file"));
        }
        Ok(resolved)
    }
}

#[test]
fn windows_system_programs_accept_case_variants_but_not_other_directories() {
    let system = Path::new("C:/Windows/system32");
    for name in [
        "cmd.exe",
        "findstr.exe",
        "WindowsPowerShell/v1.0/powershell.exe",
    ] {
        let requested = Path::new("C:/WINDOWS/System32").join(name);
        assert_eq!(
            windows_program(system, &requested).unwrap(),
            system.join(name)
        );
    }
    for name in [
        "cmd.exe",
        "D:/Windows/System32/cmd.exe",
        "C:/Windows/System32/../cmd.exe",
        "C:/Windows/System32/other/cmd.exe",
        "C:/Windows/System32/WindowsPowerShell/v1.0/other.exe",
    ] {
        assert!(windows_program(system, Path::new(name)).is_err());
    }
}
