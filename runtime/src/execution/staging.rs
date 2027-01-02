//! Materialize the selected files for hosts without mount namespaces.
use super::pipeline::{Plan, Process};
use super::{denied, grants, platform};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

pub(super) struct Prepared {
    guard: platform::Guard,
    plan: Plan,
    cwd: PathBuf,
    staging: Staging,
}

pub(super) struct Staging {
    temp: TempDir,
    #[cfg(windows)]
    edits: Option<platform::Edits>,
}

impl Staging {
    pub(super) fn finish(self, _work: &Path) -> io::Result<()> {
        #[cfg(windows)]
        if let Some(edits) = self.edits {
            edits.apply(_work)?;
        }
        self.temp.close()
    }
}

pub(super) fn copy_file(
    mut source: File,
    dest: &Path,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<()> {
    let mut out = File::create_new(dest)?;
    const CHUNK: u64 = 1024 * 1024;
    loop {
        check()?;
        if io::copy(&mut source.by_ref().take(CHUNK), &mut out)? < CHUNK {
            break;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        out.set_permissions(fs::Permissions::from_mode(
            source.metadata()?.permissions().mode() & 0o777,
        ))?;
    }
    Ok(())
}

fn copy_tree(source: &Path, dest: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    if dest.starts_with(source) {
        return Err(denied("staging inside a grant"));
    }
    let mut pending = vec![(source.to_owned(), dest.to_owned())];
    while let Some((source, dest)) = pending.pop() {
        check()?;
        let file = super::grants::pin(&source, |m| m.is_file() || m.is_dir())?;
        if file.metadata()?.is_file() {
            copy_file(file, &dest, check)?;
            continue;
        }
        fs::create_dir(&dest)?;
        for entry in fs::read_dir(source)? {
            check()?;
            let entry = entry?;
            if !entry.file_name().eq_ignore_ascii_case(".git") {
                pending.push((entry.path(), dest.join(entry.file_name())));
            }
        }
    }
    Ok(())
}

impl Plan {
    fn stage(mut self, check: &dyn Fn() -> io::Result<()>) -> io::Result<Prepared> {
        check()?;
        let source = grants::path(&self.work)?;
        let temp = platform::temporary()?;
        let base = temp.path();
        if base.starts_with(&source) {
            return Err(denied("scratch directory inside workspace"));
        }
        for name in ["home", "tmp", "inputs", "tools", "evidence"] {
            fs::create_dir(base.join(name))?;
        }
        #[cfg(unix)]
        let candidate = source;
        #[cfg(windows)]
        let candidate = base.join(if self.scratch { "candidate" } else { "work" });
        #[cfg(windows)]
        let edits = if self.writable {
            Some(platform::Edits::new(&source, check)?)
        } else {
            None
        };
        #[cfg(windows)]
        copy_tree(&source, &candidate, check)?;
        let work = if self.scratch {
            let work = base.join("work");
            copy_tree(&candidate, &work, check)?;
            work
        } else {
            candidate.clone()
        };
        #[cfg(windows)]
        if source.join(".git").try_exists()? {
            File::create_new(work.join(".git"))?;
        }
        self.set_paths(base, &work, &candidate)?;
        for (file, relative) in self.files.drain(..) {
            let dest = base.join(&relative);
            if file.metadata()?.is_file() {
                fs::create_dir_all(dest.parent().unwrap())?;
                copy_file(file, &dest, check)?;
            } else {
                copy_tree(&grants::path(&file)?, &dest, check)?;
            }
        }
        check()?;
        let guard = platform::Guard::new(&self, base, &work)?;
        Ok(Prepared {
            guard,
            plan: self,
            cwd: work,
            staging: Staging {
                temp,
                #[cfg(windows)]
                edits,
            },
        })
    }
}

pub(super) async fn prepare(
    plan: Plan,
    staging: tokio::sync::oneshot::Sender<()>,
) -> io::Result<Prepared> {
    tokio::task::spawn_blocking(move || {
        plan.stage(&|| {
            if staging.is_closed() {
                Err(io::ErrorKind::Interrupted.into())
            } else {
                Ok(())
            }
        })
    })
    .await?
}

impl Prepared {
    pub(super) fn launch(self) -> io::Result<Process> {
        let (guard, child, pid) = self.guard.launch(self.plan, &self.cwd)?;
        Ok(Process {
            child,
            pid,
            guard,
            cwd: self.cwd,
            staging: self.staging,
        })
    }

    pub(super) async fn discard(self) -> io::Result<()> {
        tokio::task::spawn_blocking(move || self.staging.temp.close()).await?
    }
}
