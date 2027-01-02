//! Local Win32 paths and file identity shared by worktrees and confinement.
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::{Authorization::*, *};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

pub(crate) fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

pub(crate) fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn status(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

#[derive(Default)]
pub(crate) struct Local(pub(crate) *mut std::ffi::c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: Local owns one Win32 LocalAlloc result (or null).
        unsafe {
            LocalFree(self.0);
        }
    }
}

pub(crate) fn private(dir: &File) -> io::Result<()> {
    let mut descriptor = Local::default();
    let mut acl = null_mut();
    let mut owner = null_mut();
    let mut token = null_mut();
    let mut user = [0usize; 32];
    let mut size = 0;
    // SAFETY: the descriptor owns the ACL and all returned ACEs. The aligned
    // token buffer holds TOKEN_USER and its SID through the comparisons.
    unsafe {
        check(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut token,
        ))?;
        let token = OwnedHandle::from_raw_handle(token);
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut size,
        ))?;
        let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        status(GetSecurityInfo(
            dir.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor.0,
        ))?;
        if acl.is_null()
            || owner.is_null()
            || (EqualSid(owner, sid) == 0
                && IsWellKnownSid(owner, WinBuiltinAdministratorsSid) == 0)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        for index in 0..(*acl).AceCount {
            let mut ace = null_mut();
            check(GetAce(acl, index.into(), &mut ace))?;
            match (*ace.cast::<ACE_HEADER>()).AceType as u32 {
                ACCESS_DENIED_ACE_TYPE => continue,
                ACCESS_ALLOWED_ACE_TYPE => {
                    let trustee = (&raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast();
                    if EqualSid(trustee, sid) != 0
                        || [
                            WinLocalSystemSid,
                            WinBuiltinAdministratorsSid,
                            WinCreatorOwnerSid,
                            // Python's mkdir(0o700) grants OWNER RIGHTS (S-1-3-4).
                            // This refers to the owner already verified above.
                            WinCreatorOwnerRightsSid,
                        ]
                        .iter()
                        .any(|&kind| IsWellKnownSid(trustee, kind) != 0)
                    {
                        continue;
                    }
                }
                _ => (),
            }
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

fn from_buffer(buffer: &[u16], size: u32) -> io::Result<PathBuf> {
    if size == 0 || size as usize >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_wide(&buffer[..size as usize]).into())
}

pub(crate) fn system() -> io::Result<PathBuf> {
    let mut buffer = [0; 32768];
    // SAFETY: the buffer has room for the requested number of UTF-16 units.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    from_buffer(&buffer, len)
}

pub(crate) fn local(path: &Path) -> io::Result<PathBuf> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) || !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name = path
        .to_str()
        .ok_or(io::ErrorKind::InvalidInput)?
        .trim_start_matches(r"\\?\");
    if name[2..].contains(':') || name.contains('\0') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(PathBuf::from(name))
}

pub(crate) fn canonical(path: &Path) -> io::Result<PathBuf> {
    let plain = local(path)?;
    let resolved = local(&path.canonicalize()?)?;
    if resolved != plain || resolved.parent().is_none() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(resolved)
}

pub(crate) fn path(file: &File) -> io::Result<PathBuf> {
    let mut buffer = vec![0; 32768];
    // SAFETY: the file remains open and the buffer is valid for the full call.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            0,
        )
    };
    local(&from_buffer(&buffer, len)?)
}

pub(crate) fn identity(file: &File) -> io::Result<(u32, u32, u32)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is borrowed from a live file, and info is writable.
    check(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 && info.nNumberOfLinks != 1)
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

pub(crate) fn open(name: &Path) -> io::Result<File> {
    let expected = canonical(name)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(name)?;
    identity(&file)?;
    if path(&file)? != expected {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}
