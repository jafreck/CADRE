//! Copy back only changed files, after job teardown and a full tree preflight.
use super::super::{pipeline::text, staging::copy_file};
use crate::windows::{identity, open};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(PartialEq)]
struct Entry {
    id: (u32, u32, u32),
    file: Option<(u64, SystemTime)>,
}

type Snapshot = BTreeMap<PathBuf, Entry>;

fn scan(root: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<Snapshot> {
    let mut entries = Snapshot::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        check()?;
        let path = root.join(&relative);
        let handle = open(&path)?;
        let meta = handle.metadata()?;
        let file = if meta.is_dir() {
            for entry in fs::read_dir(&path)? {
                let name = entry?.file_name();
                let part = text(Path::new(&name))?;
                if part.eq_ignore_ascii_case(".git") {
                    continue;
                }
                if part.ends_with(['.', ' '])
                    || part.contains(':')
                    || part.eq_ignore_ascii_case("git~1")
                {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                pending.push(relative.join(name));
            }
            None
        } else if meta.is_file() {
            Some((meta.len(), meta.modified()?))
        } else {
            return Err(io::ErrorKind::PermissionDenied.into());
        };
        entries.insert(
            relative,
            Entry {
                id: identity(&handle)?,
                file,
            },
        );
    }
    Ok(entries)
}

fn identical(mut left: File, mut right: File) -> io::Result<bool> {
    if left.metadata()?.len() != right.metadata()?.len() {
        return Ok(false);
    }
    let mut a = [0; 8192];
    let mut b = [0; 8192];
    loop {
        let n = left.read(&mut a)?;
        if n == 0 {
            return Ok(true);
        }
        right.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
    }
}

pub(in crate::execution::driver) struct Edits {
    root: PathBuf,
    before: Snapshot,
}

impl Edits {
    pub(in crate::execution::driver) fn new(
        root: &Path,
        check: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<Self> {
        Ok(Self {
            root: root.to_owned(),
            before: scan(root, check)?,
        })
    }

    pub(in crate::execution::driver) fn apply(self, work: &Path) -> io::Result<()> {
        let after = scan(work, &|| Ok(()))?;
        if scan(&self.root, &|| Ok(()))? != self.before {
            return Err(io::Error::other("concurrent workspace modification"));
        }
        for (relative, entry) in self.before.iter().rev() {
            if after
                .get(relative)
                .is_some_and(|new| new.file.is_some() == entry.file.is_some())
            {
                continue;
            }
            let dest = self.root.join(relative);
            if entry.file.is_some() {
                fs::remove_file(dest)?;
            } else {
                fs::remove_dir(dest)?;
            }
        }
        for (relative, entry) in after {
            let dest = self.root.join(&relative);
            if entry.file.is_none() {
                if !dest.try_exists()? {
                    fs::create_dir(dest)?;
                }
                continue;
            }
            let source = work.join(&relative);
            if dest.try_exists()? {
                if identical(open(&source)?, open(&dest)?)? {
                    continue;
                }
                let mut replacement = tempfile::NamedTempFile::new_in(dest.parent().unwrap())?;
                io::copy(&mut open(&source)?, &mut replacement)?;
                replacement.persist(dest).map_err(|e| e.error)?;
            } else {
                copy_file(open(&source)?, &dest, &|| Ok(()))?;
            }
        }
        Ok(())
    }
}
