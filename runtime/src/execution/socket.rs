//! Private Unix-domain endpoints for offline verification services.
#[cfg(target_os = "linux")]
use super::grants::{below, check_mount_aliases, private_directory};
use super::policy::valid_name;
use super::{Sandbox, Service, denied, platform};
#[cfg(target_os = "linux")]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;

impl Service {
    pub(super) fn validate(&self, name: &str) -> io::Result<()> {
        // Linux sockaddr_un.sun_path includes a terminating NUL.
        if !valid_name(name, b".")
            || (cfg!(target_os = "linux") && "/services//socket".len() + name.len() >= 108)
            || self.args.iter().any(|arg| arg.contains('\0'))
        {
            return Err(denied("invalid service grant"));
        }
        Ok(())
    }
}

pub(super) struct Socket {
    pub(super) name: String,
    pub(super) directory: tempfile::TempDir,
    #[cfg(target_os = "linux")]
    pub(super) pin: File,
}

impl Socket {
    #[cfg(target_os = "linux")]
    pub(super) fn new(name: &str, sandbox: &Sandbox) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let policy = &sandbox.policy;
        let parent = std::env::temp_dir().canonicalize()?;
        if std::iter::once(&policy.root)
            .chain(policy.inputs.values())
            .chain(policy.toolchains.values())
            .chain(&policy.transcript_directory)
            .chain(&policy.command_directory)
            .any(|mount| parent.starts_with(mount))
            || platform::RUNTIME
                .iter()
                .any(|mount| parent.starts_with(mount))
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
            name: name.into(),
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn new(name: &str, _: &Sandbox) -> io::Result<Self> {
        let socket = Self {
            name: name.into(),
            directory: platform::temporary()?,
        };
        if socket.endpoint().as_os_str().len() >= 104 {
            return Err(denied("service endpoint too long"));
        }
        Ok(socket)
    }

    pub(super) fn directory_in_child(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        return PathBuf::from("/services").join(&self.name);
        #[cfg(not(target_os = "linux"))]
        self.directory.path().into()
    }

    pub(super) fn endpoint(&self) -> PathBuf {
        self.directory_in_child().join("socket")
    }

    pub(super) fn close(self) -> io::Result<()> {
        self.directory.close()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn listening(&self, pid: u32) -> io::Result<bool> {
        use std::io::BufRead;
        use std::path::Path;
        if !below(&self.pin, Path::new("socket"))?
            .metadata()?
            .file_type()
            .is_socket()
        {
            return Ok(false);
        }
        // Observe SO_ACCEPTCON in the service's network namespace. A probe
        // connection would consume a request and could break its protocol.
        let table = File::open(format!("/proc/{pid}/net/unix"))?;
        let path = self.endpoint();
        for line in io::BufReader::new(io::Read::take(table, super::CAPTURE as u64)).lines() {
            let line = line?;
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            if let [_, _, _, "00010000", _, _, _, address] = fields.as_slice()
                && Path::new(address) == path
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn listening(&self, _: u32) -> io::Result<bool> {
        Ok(self.endpoint().symlink_metadata()?.file_type().is_socket())
    }

    #[cfg(windows)]
    pub(super) fn listening(&self, _: u32) -> io::Result<bool> {
        use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
        Ok(self.open_endpoint(FILE_READ_ATTRIBUTES)?.is_some())
    }

    #[cfg(windows)]
    pub(super) fn open_endpoint(&self, access: u32) -> io::Result<Option<std::fs::File>> {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::*;
        use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_AF_UNIX;
        let file = std::fs::OpenOptions::new()
            .access_mode(access)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.endpoint())?;
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: query the endpoint itself, without following reparse points.
        crate::windows::check(unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileAttributeTagInfo,
                (&raw mut tag).cast(),
                size_of_val(&tag) as u32,
            )
        })?;
        Ok((tag.ReparseTag == IO_REPARSE_TAG_AF_UNIX).then_some(file))
    }
}
