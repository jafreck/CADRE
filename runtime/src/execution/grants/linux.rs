//! Linux descriptor pinning, private directories and grant identity.
use super::denied;
use rustix::fs::{AtFlags, Mode, OFlags, ResolveFlags, StatxFlags, openat2, statx};
use rustix::io::Errno;
use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::Path;

pub(super) fn open(path: &Path) -> io::Result<File> {
    if !path.is_absolute()
        || path.parent().is_none()
        || path.canonicalize()?.as_os_str() != path.as_os_str()
    {
        return Err(denied("authorization requires a canonical non-root path"));
    }
    Ok(File::from(openat2(
        rustix::fs::CWD,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?))
}

pub(in super::super) fn below(root: &File, path: &Path) -> Result<File, Errno> {
    openat2(
        root,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .map(File::from)
}

// Canonical paths cannot distinguish two bind mounts of the same tree.
// Require one view per filesystem so separate grants cannot alias each other.
pub(in super::super) fn check_mount_aliases<'a>(
    files: impl Iterator<Item = &'a File>,
) -> io::Result<()> {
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
