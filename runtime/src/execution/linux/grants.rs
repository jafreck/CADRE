//! Linux descriptor pinning, private directories and grant identity.
use super::platform::RUNTIME;
use super::policy::valid_name;
use super::{Policy, Sandbox, denied};
use rustix::fs::{AtFlags, Mode, OFlags, ResolveFlags, StatxFlags, openat2, statx};
use rustix::io::Errno;
use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

pub(super) fn pin(path: &Path, valid: fn(&Metadata) -> bool) -> io::Result<File> {
    if !path.is_absolute()
        || path.parent().is_none()
        || path.canonicalize()?.as_os_str() != path.as_os_str()
    {
        return Err(denied("authorization requires a canonical non-root path"));
    }
    let file = File::from(openat2(
        rustix::fs::CWD,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    let meta = file.metadata()?;
    if !valid(&meta) || (meta.is_file() && meta.nlink() != 1) {
        return Err(denied("invalid authorized file type"));
    }
    Ok(file)
}

pub(super) fn private_directory(path: &Path) -> io::Result<File> {
    pin(path, |meta| {
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o7777 == 0o700
    })
}

pub(super) fn below(root: &File, path: &Path) -> Result<File, Errno> {
    openat2(
        root,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .map(File::from)
}

pub(super) fn validate_mounts(policy: &Policy) -> io::Result<()> {
    let mut reserved = vec![policy.root.as_path()];
    reserved.extend(policy.tool.as_deref());
    reserved.extend(RUNTIME.map(Path::new));
    for path in policy
        .transcript_directory
        .iter()
        .chain(&policy.command_directory)
        .chain(policy.inputs.values())
        .chain(policy.toolchains.values())
    {
        if path.parent() == Some(Path::new("/"))
            || std::env::var_os("HOME").is_some_and(|home| path == Path::new(&home))
            || ["/dev", "/proc", "/sys", "/run", "/etc", "/boot"]
                .iter()
                .any(|root| path.starts_with(root))
            || path.iter().any(|part| {
                matches!(
                    part.to_str(),
                    Some(".git" | ".ssh" | ".gnupg" | ".aws" | ".kube" | ".docker")
                )
            })
            || reserved
                .iter()
                .any(|other| path.starts_with(other) || other.starts_with(path))
        {
            return Err(denied("expected separate, non-sensitive grants"));
        }
        reserved.push(path);
    }
    Ok(())
}

// Canonical paths cannot distinguish two bind mounts of the same tree.
// Require one view per filesystem so separate grants cannot alias each other.
pub(super) fn check_mount_aliases<'a>(files: impl Iterator<Item = &'a File>) -> io::Result<()> {
    let mut mounts = BTreeMap::new();
    for file in files {
        let stat = statx(file, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
        let device = (stat.stx_dev_major, stat.stx_dev_minor);
        if stat.stx_mask & StatxFlags::MNT_ID.bits() == 0
            || mounts
                .insert(device, stat.stx_mnt_id)
                .is_some_and(|id| id != stat.stx_mnt_id)
        {
            return Err(denied("ambiguous mount aliases"));
        }
    }
    Ok(())
}

impl Sandbox {
    pub(super) fn evidence(&self, id: &str) -> io::Result<[(File, &'static str); 2]> {
        let logs = self
            .command_logs
            .as_ref()
            .filter(|_| valid_name(id, b""))
            .ok_or_else(|| denied("invalid command evidence grant"))?;
        let dir = below(logs, Path::new(&format!("{id}.command")))?;
        let stream = |name| {
            let file = below(&dir, Path::new(name))?;
            let meta = file.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 {
                return Err(denied("expected a finalized command stream"));
            }
            Ok((file, name))
        };
        Ok([stream("stdout")?, stream("stderr")?])
    }

    pub(super) fn check_program(&self, program: &str, toolchains: &[String]) -> io::Result<()> {
        let meta = if program == "/tool" {
            self.tool
                .as_ref()
                .ok_or_else(|| denied("missing tool grant"))?
                .metadata()?
        } else if Path::new(program).parent() == Some(Path::new("/usr/bin")) {
            Path::new(program).metadata()?
        } else if let Some((name, file)) = program
            .strip_prefix("/tools/")
            .and_then(|path| path.split_once("/bin/"))
        {
            if !toolchains.iter().any(|grant| grant == name) || !valid_name(file, b".+") {
                return Err(denied("expected a selected toolchain executable"));
            }
            below(&self.toolchains[name], &Path::new("bin").join(file))?.metadata()?
        } else {
            return Err(denied("expected a runtime program or authorized tool"));
        };
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            return Err(denied("not an executable file"));
        }
        Ok(())
    }
}
