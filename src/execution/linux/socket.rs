//! Private Unix-domain endpoints for offline verification services.
use super::grants::{below, check_mount_aliases, private_directory};
use super::platform::RUNTIME;
use super::policy::valid_name;
use super::{CAPTURE, Sandbox, Service, denied};
use rustix::process::Pid;
use std::fs::File;
use std::io::{self, BufRead};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;

impl Service {
    pub(super) fn validate(&self, name: &str) -> io::Result<()> {
        // Linux sockaddr_un.sun_path includes a terminating NUL.
        if !valid_name(name, b".")
            || "/services//socket".len() + name.len() >= 108
            || self.args.iter().any(|arg| arg.contains('\0'))
        {
            return Err(denied("invalid service grant"));
        }
        Ok(())
    }
}

pub(super) struct Socket {
    directory: tempfile::TempDir,
    pin: File,
    path: String,
}

impl Socket {
    pub(super) fn new(name: &str, sandbox: &Sandbox) -> io::Result<Self> {
        let policy = &sandbox.policy;
        let parent = std::env::temp_dir().canonicalize()?;
        if std::iter::once(&policy.root)
            .chain(policy.inputs.values())
            .chain(policy.toolchains.values())
            .chain(&policy.transcript_directory)
            .chain(&policy.command_directory)
            .any(|mount| parent.starts_with(mount))
            || RUNTIME.iter().any(|mount| parent.starts_with(mount))
        {
            return Err(denied("service sockets must be outside sandbox grants"));
        }
        let directory = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let pin = private_directory(directory.path())?;
        check_mount_aliases(
            [&pin, &sandbox.root]
                .into_iter()
                .chain(sandbox.inputs.values())
                .chain(sandbox.toolchains.values()),
        )?;
        Ok(Self {
            pin,
            directory,
            path: format!("/services/{name}"),
        })
    }

    pub(super) fn mount(&self, writable: bool) -> io::Result<(File, String, bool)> {
        Ok((self.pin.try_clone()?, self.path.clone(), writable))
    }

    pub(super) fn close(self) -> io::Result<()> {
        self.directory.close()
    }

    pub(super) fn listening(&self, pid: Pid) -> io::Result<bool> {
        if !below(&self.pin, Path::new("socket"))?
            .metadata()?
            .file_type()
            .is_socket()
        {
            return Ok(false);
        }
        // Observe SO_ACCEPTCON in the service's network namespace. A probe
        // connection would consume a request and could break its protocol.
        let table = File::open(format!("/proc/{}/net/unix", pid.as_raw_nonzero()))?;
        let path = format!("{}/socket", self.path);
        for line in io::BufReader::new(io::Read::take(table, CAPTURE as u64)).lines() {
            let line = line?;
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            if let [_, _, _, "00010000", _, _, _, address] = fields.as_slice()
                && *address == path
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
