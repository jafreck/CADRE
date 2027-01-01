//! Windows `AppContainer` + Job Object launcher reading its configuration from
//! a length-prefixed binary frame over an inherited pipe (never temp files).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write;
use std::process::ExitCode;

/// Options parsed for `cadre-helper appcontainer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppContainerArgs {
    /// Optional raw inherited OS pipe handle containing the binary config frame.
    /// When `None`, the config frame is read from `stdin`.
    pub config_handle: Option<u64>,
}

/// Quote an argument according to Windows `CreateProcessW` / `CommandLineToArgvW` rules.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0B' | '"'))
    {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..=(backslashes * 2) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Case-insensitive lookup in an environment map (Windows env key semantics).
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn env_get_ci(env: &BTreeMap<String, String>, target: &str) -> Option<String> {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(target))
        .map(|(_, v)| v.clone())
}

/// Format a JSON-escaped string literal without `serde_json`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\x08' => out.push_str("\\b"),
            '\x0C' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let code = c as u32;
                let _ = write!(out, "\\u{code:04x}");
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Returns true iff `candidate` is strictly inside at least one Windows root path.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn is_strictly_inside_any(candidate: &str, roots: &[String]) -> bool {
    let norm = candidate.trim_end_matches(['\\', '/']).to_ascii_lowercase();
    roots.iter().any(|root| {
        let mut prefix = root.trim_end_matches(['\\', '/']).to_ascii_lowercase();
        prefix.push('\\');
        norm.starts_with(&prefix)
    })
}

/// Reduce a list of Windows directory roots to the minimal non-overlapping set,
/// skipping any root already covered by `skip_inside`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn minimal_roots(roots: &[String], skip_inside: &[String]) -> Vec<String> {
    let norm = |p: &str| p.trim_end_matches(['\\', '/']).to_ascii_lowercase();
    let mut sorted: Vec<String> = roots.iter().filter(|r| !r.is_empty()).cloned().collect();
    sorted.sort_by_key(|r| norm(r).len());
    let mut kept: Vec<String> = Vec::new();
    for root in sorted {
        let key = norm(&root);
        let covered_by_skip = skip_inside.iter().any(|s| {
            let sk = norm(s);
            key == sk || key.starts_with(&format!("{sk}\\"))
        });
        if covered_by_skip {
            continue;
        }
        let covered_by_kept = kept.iter().any(|k| {
            let kk = norm(k);
            key == kk || key.starts_with(&format!("{kk}\\"))
        });
        if !covered_by_kept {
            kept.push(root);
        }
    }
    kept
}

/// Execute `cadre-helper appcontainer`.
pub fn run(args: &AppContainerArgs, stderr: &mut dyn Write) -> ExitCode {
    #[cfg(windows)]
    {
        match win::run(args) {
            Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
            Err(err) => {
                let _ = writeln!(stderr, "{err}");
                ExitCode::from(125)
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = args;
        let _ = writeln!(
            stderr,
            "cadre-helper appcontainer is only supported on Windows"
        );
        ExitCode::from(125)
    }
}

#[cfg(windows)]
mod win {
    use super::{
        AppContainerArgs, env_get_ci, is_strictly_inside_any, json_string, minimal_roots, quote_arg,
    };
    use crate::protocol::{AppContainerConfig, read_frame};
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::{OsStr, OsString};
    use std::fmt::Write as _;
    use std::fs::{self, File};
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, GetLastError, HANDLE,
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation, WAIT_ABANDONED,
        WAIT_FAILED, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, INVALID_SOCKET, IPPROTO_TCP, SOCK_STREAM, SOCKADDR, SOCKADDR_IN, SOCKET,
        SOCKET_ERROR, WSACleanup, WSADATA, WSAStartup, bind, closesocket, getsockname, listen,
        socket,
    };
    use windows_sys::Win32::Security::Authorization::{
        ACCESS_MODE, ConvertSecurityDescriptorToStringSecurityDescriptorW,
        ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW, DENY_ACCESS,
        EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, REVOKE_ACCESS, SE_FILE_OBJECT,
        SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeleteAppContainerProfile,
        DeriveAppContainerSidFromAppContainerName,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION,
        AclSizeInformation, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, FreeSid,
        GetAce, GetAclInformation, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
        InitializeSecurityDescriptor, OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SECURITY_CAPABILITIES, SECURITY_DESCRIPTOR,
        SID_AND_ATTRIBUTES, SetKernelObjectSecurity, SetSecurityDescriptorDacl,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, DELETE, FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_EXECUTE,
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL, SYNCHRONIZE, WRITE_DAC, WRITE_OWNER,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateMutexW,
        CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        GetCurrentProcess, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
        PROCESS_INFORMATION, ReleaseMutex, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    };

    const ERROR_ALREADY_EXISTS_HRESULT: i32 = 0x8007_00B7_u32.cast_signed();
    const SDDL_REVISION_1: u32 = 1;
    const SECURITY_DESCRIPTOR_REVISION_1: u32 = 1;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_TRAVERSE: u32 = 0x0020;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const SE_GROUP_ENABLED: u32 = 0x0000_0004;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;
    const INHERIT_ONLY_ACE: u8 = 0x08;
    const ACL_MUTEX_NAME: &str = "Local\\cadre-appcontainer-acl-mutex";

    struct SavedAcl {
        path: String,
        sddl: Option<String>,
        was_protected: bool,
        no_propagate: bool,
    }

    struct CleanupGuard {
        touched: Vec<SavedAcl>,
        app_container_sid: PSID,
        profile_name: String,
        created_profile: bool,
        sockets: Vec<SOCKET>,
        wsa_started: bool,
        handles: Vec<HANDLE>,
        attr_list: Vec<u8>,
        attr_list_init: bool,
        internet_sid: PSID,
        all_app_packages_sid: PSID,
    }

    struct AclMutexGuard(HANDLE);

    impl AclMutexGuard {
        unsafe fn acquire() -> Result<Self, String> {
            let name_w = to_wide(ACL_MUTEX_NAME);
            let handle = unsafe { CreateMutexW(null(), 0, name_w.as_ptr()) };
            if handle.is_null() {
                return Err(format!("CreateMutexW failed: {}", unsafe {
                    GetLastError()
                }));
            }
            let wait = unsafe { WaitForSingleObject(handle, INFINITE) };
            if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
                let err = unsafe { GetLastError() };
                unsafe { CloseHandle(handle) };
                return Err(format!("WaitForSingleObject(ACL mutex) failed: {err}"));
            }
            Ok(Self(handle))
        }
    }

    impl Drop for AclMutexGuard {
        fn drop(&mut self) {
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }

    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            unsafe {
                for &sock in &self.sockets {
                    closesocket(sock);
                }
                if self.wsa_started {
                    WSACleanup();
                }
                for &h in &self.handles {
                    if !h.is_null() && h != INVALID_HANDLE_VALUE {
                        CloseHandle(h);
                    }
                }
                if self.attr_list_init {
                    DeleteProcThreadAttributeList(self.attr_list.as_mut_ptr().cast());
                }
                if !self.internet_sid.is_null() {
                    LocalFree(self.internet_sid);
                }
                if !self.all_app_packages_sid.is_null() {
                    LocalFree(self.all_app_packages_sid);
                }
                if !self.app_container_sid.is_null() && !self.touched.is_empty() {
                    let _acl_lock = AclMutexGuard::acquire().ok();
                    for entry in self.touched.iter().rev() {
                        revoke_access(&entry.path, self.app_container_sid, entry);
                    }
                }
                if self.created_profile {
                    let name_w = to_wide(&self.profile_name);
                    DeleteAppContainerProfile(name_w.as_ptr());
                }
                if !self.app_container_sid.is_null() {
                    FreeSid(self.app_container_sid);
                }
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn read_config_from_ipc(args: &AppContainerArgs) -> Result<AppContainerConfig, String> {
        match args.config_handle {
            Some(raw) => {
                let raw_usize = usize::try_from(raw)
                    .map_err(|_| format!("invalid config handle value: {raw}"))?;
                let raw_handle = raw_usize as RawHandle;
                if raw_handle.is_null() || raw_handle == INVALID_HANDLE_VALUE {
                    return Err("config handle is null or INVALID_HANDLE_VALUE".to_owned());
                }
                // SAFETY: Caller passed ownership of an inherited anonymous pipe read handle.
                // Dropping `file` immediately closes the handle before launching the target child.
                let mut file = unsafe { File::from_raw_handle(raw_handle) };
                read_frame(&mut file)
                    .map_err(|err| format!("failed to read AppContainer config from pipe: {err}"))
            }
            None => {
                let mut stdin = io::stdin().lock();
                read_frame(&mut stdin)
                    .map_err(|err| format!("failed to read AppContainer config from stdin: {err}"))
            }
        }
    }

    fn resolve_executable(executable: &str, env: &BTreeMap<String, String>) -> String {
        let p = Path::new(executable);
        if p.is_absolute() {
            return executable.to_owned();
        }
        let path_var = env_get_ci(env, "PATH")
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        let pathext_var = env_get_ci(env, "PATHEXT")
            .or_else(|| std::env::var("PATHEXT").ok())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_owned());
        let exts: Vec<&str> = pathext_var
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let has_ext = p.extension().is_some();
        for dir in path_var.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let base = Path::new(dir);
            if has_ext {
                let candidate = base.join(executable);
                if candidate.is_file() {
                    return candidate.to_string_lossy().into_owned();
                }
            }
            for ext in &exts {
                let candidate = base.join(format!("{executable}{ext}"));
                if candidate.is_file() {
                    return candidate.to_string_lossy().into_owned();
                }
            }
            let bare = base.join(executable);
            if bare.is_file() {
                return bare.to_string_lossy().into_owned();
            }
        }
        executable.to_owned()
    }

    fn build_env_block(env: &BTreeMap<String, String>) -> Vec<u16> {
        let mut entries: Vec<(&String, &String)> = env.iter().collect();
        entries.sort_by(|(a, _), (b, _)| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
        let mut block: Vec<u16> = Vec::new();
        for (k, v) in entries {
            block.extend(OsStr::new(k).encode_wide());
            block.push(u16::from(b'='));
            block.extend(OsStr::new(v).encode_wide());
            block.push(0);
        }
        block.push(0);
        block
    }

    fn make_ea(
        sid: PSID,
        access_mode: ACCESS_MODE,
        permissions: u32,
        inheritance: u32,
    ) -> EXPLICIT_ACCESS_W {
        EXPLICIT_ACCESS_W {
            grfAccessPermissions: permissions,
            grfAccessMode: access_mode,
            grfInheritance: inheritance,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: null_mut(),
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: sid.cast::<u16>(),
            },
        }
    }

    unsafe fn read_sddl(sd: PSECURITY_DESCRIPTOR) -> Result<(String, bool), String> {
        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) };
        let was_protected = (control & SE_DACL_PROTECTED) != 0;
        let mut sddl_ptr: *mut u16 = null_mut();
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut sddl_ptr,
                null_mut(),
            )
        };
        if ok == 0 || sddl_ptr.is_null() {
            return Err(format!(
                "ConvertSecurityDescriptorToStringSecurityDescriptorW failed: {}",
                unsafe { GetLastError() }
            ));
        }
        let mut len = 0usize;
        while unsafe { *sddl_ptr.add(len) } != 0 {
            len += 1;
        }
        let sddl = OsString::from_wide(unsafe { std::slice::from_raw_parts(sddl_ptr, len) })
            .to_string_lossy()
            .into_owned();
        unsafe { LocalFree(sddl_ptr.cast()) };
        Ok((sddl, was_protected))
    }

    unsafe fn set_dacl_no_propagate(path_w: &[u16], dacl: *mut ACL) -> Result<(), String> {
        let handle = unsafe {
            CreateFileW(
                path_w.as_ptr(),
                READ_CONTROL | WRITE_DAC,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(format!("CreateFileW failed: {}", unsafe { GetLastError() }));
        }
        let mut sd: SECURITY_DESCRIPTOR = unsafe { zeroed() };
        let sd_ptr = (&raw mut sd).cast();
        let ok = if unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION_1) }
            == 0
        {
            Err(format!("InitializeSecurityDescriptor failed: {}", unsafe {
                GetLastError()
            }))
        } else if unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, dacl, 0) } == 0 {
            Err(format!("SetSecurityDescriptorDacl failed: {}", unsafe {
                GetLastError()
            }))
        } else if unsafe { SetKernelObjectSecurity(handle, DACL_SECURITY_INFORMATION, sd_ptr) } == 0
        {
            Err(format!("SetKernelObjectSecurity failed: {}", unsafe {
                GetLastError()
            }))
        } else {
            Ok(())
        };
        unsafe { CloseHandle(handle) };
        ok
    }

    unsafe fn dacl_grants_to_all_app_packages(
        dacl: *mut ACL,
        all_app_packages_sid: PSID,
        app_container_sid: PSID,
        required_rights: u32,
        need_inherit: bool,
    ) -> bool {
        if all_app_packages_sid.is_null() {
            return false;
        }
        if dacl.is_null() {
            return true;
        }
        let mut info: ACL_SIZE_INFORMATION = unsafe { zeroed() };
        if unsafe {
            GetAclInformation(
                dacl,
                (&raw mut info).cast(),
                u32::try_from(size_of::<ACL_SIZE_INFORMATION>()).unwrap_or(0),
                AclSizeInformation,
            )
        } == 0
        {
            return false;
        }
        let inherit_flags = u8::try_from(CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE).unwrap_or(0);
        let mut self_mask: u32 = 0;
        let mut inherit_mask: u32 = 0;
        for i in 0..info.AceCount {
            let mut ace_ptr: *mut core::ffi::c_void = null_mut();
            if unsafe { GetAce(dacl, i, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
                return false;
            }
            let header = unsafe { &*ace_ptr.cast::<ACE_HEADER>() };
            if header.AceType == ACCESS_DENIED_ACE_TYPE {
                let ace = unsafe { &*ace_ptr.cast::<ACCESS_DENIED_ACE>() };
                let ace_sid = (&raw const ace.SidStart).cast_mut().cast();
                if unsafe { EqualSid(ace_sid, all_app_packages_sid) } != 0
                    || unsafe { EqualSid(ace_sid, app_container_sid) } != 0
                {
                    return false;
                }
            } else if header.AceType == ACCESS_ALLOWED_ACE_TYPE {
                let ace = unsafe { &*ace_ptr.cast::<ACCESS_ALLOWED_ACE>() };
                let ace_sid = (&raw const ace.SidStart).cast_mut().cast();
                if unsafe { EqualSid(ace_sid, all_app_packages_sid) } != 0 {
                    if (header.AceFlags & INHERIT_ONLY_ACE) == 0 {
                        self_mask |= ace.Mask;
                    }
                    if (header.AceFlags & inherit_flags) == inherit_flags {
                        inherit_mask |= ace.Mask;
                    }
                }
            }
        }
        (self_mask & required_rights) == required_rights
            && (!need_inherit || (inherit_mask & required_rights) == required_rights)
    }

    #[derive(Clone, Copy)]
    enum AclMode {
        Grant,
        Deny {
            inside_writable: bool,
            preserve_read: bool,
        },
    }

    #[derive(Clone, Copy)]
    struct AclSpec {
        mode: AclMode,
        dir_rights: u32,
        file_rights: u32,
        inherit: bool,
        required: bool,
    }

    unsafe fn get_named_dacl(path_w: &[u16]) -> Result<(*mut ACL, PSECURITY_DESCRIPTOR), String> {
        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let status = unsafe {
            GetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            )
        };
        if status != 0 {
            return Err(format!("GetNamedSecurityInfoW failed: {status}"));
        }
        Ok((dacl, sd))
    }

    fn build_acl_entries(
        sid: PSID,
        mode: AclMode,
        rights: u32,
        inheritance: u32,
    ) -> Vec<EXPLICIT_ACCESS_W> {
        let mut entries = Vec::with_capacity(3);
        let access_mode = match mode {
            AclMode::Grant => GRANT_ACCESS,
            AclMode::Deny {
                inside_writable,
                preserve_read,
            } => {
                if inside_writable {
                    entries.push(make_ea(sid, REVOKE_ACCESS, 0, inheritance));
                    if preserve_read {
                        entries.push(make_ea(
                            sid,
                            GRANT_ACCESS,
                            FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | SYNCHRONIZE,
                            inheritance,
                        ));
                    }
                }
                DENY_ACCESS
            }
        };
        entries.push(make_ea(sid, access_mode, rights, inheritance));
        entries
    }

    unsafe fn protect_dacl_before_deny(
        path_w: &[u16],
        sd: &mut PSECURITY_DESCRIPTOR,
        old_dacl: &mut *mut ACL,
    ) -> Result<(String, bool), String> {
        let (sddl, was_protected) = unsafe { read_sddl(*sd)? };
        if !was_protected {
            let p_status = unsafe {
                SetNamedSecurityInfoW(
                    path_w.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    *old_dacl,
                    null_mut(),
                )
            };
            if p_status != 0 {
                return Err(format!(
                    "SetNamedSecurityInfoW(PROTECTED) failed: {p_status}"
                ));
            }
            unsafe { LocalFree(*sd) };
            *sd = null_mut();
            *old_dacl = null_mut();
            let (reloaded_dacl, reloaded_sd) = unsafe { get_named_dacl(path_w) }
                .map_err(|e| format!("reload after PROTECT failed: {e}"))?;
            *old_dacl = reloaded_dacl;
            *sd = reloaded_sd;
        }
        Ok((sddl, was_protected))
    }

    unsafe fn write_dacl(
        path_w: &[u16],
        new_dacl: *mut ACL,
        no_propagate: bool,
        protect_dacl: bool,
    ) -> Result<(), String> {
        if no_propagate {
            return unsafe { set_dacl_no_propagate(path_w, new_dacl) };
        }
        let set_flags = if protect_dacl {
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            DACL_SECURITY_INFORMATION
        };
        let st = unsafe {
            SetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                set_flags,
                null_mut(),
                null_mut(),
                new_dacl,
                null_mut(),
            )
        };
        if st == 0 {
            Ok(())
        } else {
            Err(format!("SetNamedSecurityInfoW failed: {st}"))
        }
    }

    unsafe fn apply_access_inner(
        path: &str,
        is_dir: bool,
        sid: PSID,
        all_app_packages_sid: PSID,
        spec: AclSpec,
        touched: &mut Vec<SavedAcl>,
    ) -> Result<(), String> {
        let inheritance = if is_dir && spec.inherit {
            CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE
        } else {
            0
        };
        let rights = if is_dir {
            spec.dir_rights
        } else {
            spec.file_rights
        };
        let path_w = to_wide(path);
        let (mut old_dacl, mut sd) = unsafe { get_named_dacl(&path_w)? };

        if matches!(spec.mode, AclMode::Grant)
            && !spec.required
            && unsafe {
                dacl_grants_to_all_app_packages(
                    old_dacl,
                    all_app_packages_sid,
                    sid,
                    rights,
                    is_dir && spec.inherit,
                )
            }
        {
            unsafe { LocalFree(sd) };
            return Ok(());
        }

        let inside_writable = matches!(
            spec.mode,
            AclMode::Deny {
                inside_writable: true,
                ..
            }
        );
        let mut saved_sddl: Option<String> = None;
        let mut was_protected = false;
        if inside_writable {
            match unsafe { protect_dacl_before_deny(&path_w, &mut sd, &mut old_dacl) } {
                Ok((sddl, prot)) => {
                    saved_sddl = Some(sddl);
                    was_protected = prot;
                }
                Err(err) => {
                    if !sd.is_null() {
                        unsafe { LocalFree(sd) };
                    }
                    return Err(err);
                }
            }
        }

        let entries = build_acl_entries(sid, spec.mode, rights, inheritance);
        let mut new_dacl: *mut ACL = null_mut();
        let acl_status = unsafe {
            SetEntriesInAclW(
                u32::try_from(entries.len()).unwrap_or(0),
                entries.as_ptr(),
                old_dacl,
                &mut new_dacl,
            )
        };
        unsafe { LocalFree(sd) };
        if acl_status != 0 {
            return Err(format!("SetEntriesInAclW failed: {acl_status}"));
        }

        let no_propagate = !spec.inherit && is_dir;
        let set_status = unsafe { write_dacl(&path_w, new_dacl, no_propagate, inside_writable) };
        unsafe { LocalFree(new_dacl.cast()) };
        set_status?;

        touched.push(SavedAcl {
            path: path.to_owned(),
            sddl: saved_sddl,
            was_protected,
            no_propagate,
        });
        Ok(())
    }

    unsafe fn apply_access(
        path: &str,
        sid: PSID,
        all_app_packages_sid: PSID,
        spec: AclSpec,
        touched: &mut Vec<SavedAcl>,
    ) -> Result<(), String> {
        let Ok(meta) = fs::metadata(path) else {
            return Ok(());
        };
        match unsafe {
            apply_access_inner(
                path,
                meta.is_dir(),
                sid,
                all_app_packages_sid,
                spec,
                touched,
            )
        } {
            Ok(()) => Ok(()),
            Err(e) if spec.required => Err(format!("Failed to apply ACL on {path}: {e}")),
            Err(_) => Ok(()),
        }
    }

    unsafe fn revoke_access(path: &str, sid: PSID, saved: &SavedAcl) {
        if !Path::new(path).exists() {
            return;
        }
        let path_w = to_wide(path);
        if let Some(ref sddl) = saved.sddl {
            let sddl_w = to_wide(sddl);
            let mut sd: PSECURITY_DESCRIPTOR = null_mut();
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    null_mut(),
                )
            } != 0
            {
                let mut dacl: *mut ACL = null_mut();
                let mut sd_dacl_present = 0i32;
                let mut sd_dacl_defaulted = 0i32;
                let status_ok = unsafe {
                    GetSecurityDescriptorDacl(
                        sd,
                        &mut sd_dacl_present,
                        &mut dacl,
                        &mut sd_dacl_defaulted,
                    )
                } != 0
                    && sd_dacl_present != 0;
                if status_ok {
                    let flags = DACL_SECURITY_INFORMATION
                        | if saved.was_protected {
                            PROTECTED_DACL_SECURITY_INFORMATION
                        } else {
                            UNPROTECTED_DACL_SECURITY_INFORMATION
                        };
                    unsafe {
                        SetNamedSecurityInfoW(
                            path_w.as_ptr(),
                            SE_FILE_OBJECT,
                            flags,
                            null_mut(),
                            null_mut(),
                            dacl,
                            null_mut(),
                        );
                    }
                }
                unsafe { LocalFree(sd) };
            }
            return;
        }

        let Ok((old_dacl, sd)) = (unsafe { get_named_dacl(&path_w) }) else {
            return;
        };
        let entry = make_ea(sid, REVOKE_ACCESS, 0, 0);
        let mut new_dacl: *mut ACL = null_mut();
        if unsafe { SetEntriesInAclW(1, &entry, old_dacl, &mut new_dacl) } == 0 {
            if saved.no_propagate {
                let _ = unsafe { set_dacl_no_propagate(&path_w, new_dacl) };
            } else {
                unsafe {
                    SetNamedSecurityInfoW(
                        path_w.as_ptr(),
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION,
                        null_mut(),
                        null_mut(),
                        new_dacl,
                        null_mut(),
                    );
                }
            }
            unsafe { LocalFree(new_dacl.cast()) };
        }
        unsafe { LocalFree(sd) };
    }

    unsafe fn duplicate_inheritable(handle: HANDLE) -> HANDLE {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return null_mut();
        }
        let current = unsafe { GetCurrentProcess() };
        let mut dup: HANDLE = null_mut();
        if unsafe {
            DuplicateHandle(
                current,
                handle,
                current,
                &mut dup,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            )
        } == 0
        {
            return null_mut();
        }
        dup
    }

    #[allow(clippy::too_many_lines)]
    pub fn run(args: &AppContainerArgs) -> Result<i32, String> {
        let mut cfg = read_config_from_ipc(args)?;
        let mut guard = CleanupGuard {
            touched: Vec::new(),
            app_container_sid: null_mut(),
            profile_name: cfg.profile_name.clone(),
            created_profile: false,
            sockets: Vec::new(),
            wsa_started: false,
            handles: Vec::new(),
            attr_list: Vec::new(),
            attr_list_init: false,
            internet_sid: null_mut(),
            all_app_packages_sid: null_mut(),
        };

        unsafe {
            let all_app_w = to_wide("S-1-15-2-1");
            let _ = ConvertStringSidToSidW(all_app_w.as_ptr(), &mut guard.all_app_packages_sid);
            let profile_w = to_wide(&cfg.profile_name);
            let display_w = to_wide("CADRE Sandbox");
            let desc_w = to_wide("CADRE OS-confined execution profile");
            let mut hr = CreateAppContainerProfile(
                profile_w.as_ptr(),
                display_w.as_ptr(),
                desc_w.as_ptr(),
                null(),
                0,
                &mut guard.app_container_sid,
            );
            if hr == ERROR_ALREADY_EXISTS_HRESULT {
                hr = DeriveAppContainerSidFromAppContainerName(
                    profile_w.as_ptr(),
                    &mut guard.app_container_sid,
                );
            } else if hr == 0 {
                guard.created_profile = true;
            }
            if hr != 0 || guard.app_container_sid.is_null() {
                return Err(format!(
                    "CreateAppContainerProfile failed: 0x{:08X}",
                    hr.cast_unsigned()
                ));
            }

            let traverse_rights = FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE;
            let list_rights =
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE;
            let read_rights = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | SYNCHRONIZE;
            let write_rights = FILE_GENERIC_READ
                | FILE_GENERIC_WRITE
                | FILE_GENERIC_EXECUTE
                | DELETE
                | SYNCHRONIZE;
            let deny_file_rights = FILE_GENERIC_WRITE | DELETE | WRITE_DAC | WRITE_OWNER;
            let deny_dir_rights = deny_file_rights | FILE_DELETE_CHILD;

            let mut ancestors: Vec<String> = Vec::new();
            let mut seen_ancestors = BTreeSet::new();
            for root in cfg
                .read_roots
                .iter()
                .chain(cfg.list_roots.iter())
                .chain(cfg.writable_roots.iter())
                .chain(std::iter::once(&cfg.cwd))
            {
                if root.is_empty() {
                    continue;
                }
                for ancestor in Path::new(root).ancestors().skip(1) {
                    let text = ancestor.to_string_lossy().into_owned();
                    let key = text.to_ascii_lowercase();
                    if cfg
                        .deny_write_roots
                        .iter()
                        .any(|d| d.eq_ignore_ascii_case(&text))
                    {
                        continue;
                    }
                    if seen_ancestors.insert(key) {
                        ancestors.push(text);
                    }
                }
            }
            let minimal_writable = minimal_roots(&cfg.writable_roots, &[]);
            let minimal_read = minimal_roots(&cfg.read_roots, &minimal_writable);
            let acl_lock = AclMutexGuard::acquire()?;
            for ancestor in &ancestors {
                apply_access(
                    ancestor,
                    guard.app_container_sid,
                    guard.all_app_packages_sid,
                    AclSpec {
                        mode: AclMode::Grant,
                        dir_rights: traverse_rights,
                        file_rights: traverse_rights,
                        inherit: false,
                        required: false,
                    },
                    &mut guard.touched,
                )?;
            }
            for root in &minimal_read {
                apply_access(
                    root,
                    guard.app_container_sid,
                    guard.all_app_packages_sid,
                    AclSpec {
                        mode: AclMode::Grant,
                        dir_rights: read_rights,
                        file_rights: read_rights,
                        inherit: true,
                        required: false,
                    },
                    &mut guard.touched,
                )?;
            }
            for root in &cfg.list_roots {
                apply_access(
                    root,
                    guard.app_container_sid,
                    guard.all_app_packages_sid,
                    AclSpec {
                        mode: AclMode::Grant,
                        dir_rights: list_rights,
                        file_rights: list_rights,
                        inherit: false,
                        required: false,
                    },
                    &mut guard.touched,
                )?;
            }
            for root in &minimal_writable {
                apply_access(
                    root,
                    guard.app_container_sid,
                    guard.all_app_packages_sid,
                    AclSpec {
                        mode: AclMode::Grant,
                        dir_rights: write_rights,
                        file_rights: write_rights,
                        inherit: true,
                        required: true,
                    },
                    &mut guard.touched,
                )?;
            }
            for root in &cfg.deny_write_roots {
                let inside_writable = is_strictly_inside_any(root, &cfg.writable_roots);
                let preserve_read =
                    inside_writable || is_strictly_inside_any(root, &cfg.read_roots);
                apply_access(
                    root,
                    guard.app_container_sid,
                    guard.all_app_packages_sid,
                    AclSpec {
                        mode: AclMode::Deny {
                            inside_writable,
                            preserve_read,
                        },
                        dir_rights: deny_dir_rights,
                        file_rights: deny_file_rights,
                        inherit: true,
                        required: true,
                    },
                    &mut guard.touched,
                )?;
            }
            drop(acl_lock);

            if !cfg.listeners.is_empty() {
                let mut wsa: WSADATA = zeroed();
                if WSAStartup(0x0202, &mut wsa) != 0 {
                    return Err("WSAStartup failed".to_owned());
                }
                guard.wsa_started = true;
                let mut ports_json = String::from("{");
                let mut handles_json = String::from("{");
                for (i, name) in cfg.listeners.iter().enumerate() {
                    let sock = socket(i32::from(AF_INET), SOCK_STREAM, IPPROTO_TCP);
                    if sock == INVALID_SOCKET {
                        return Err("socket() failed".to_owned());
                    }
                    guard.sockets.push(sock);
                    let mut addr: SOCKADDR_IN = zeroed();
                    addr.sin_family = AF_INET;
                    addr.sin_addr.S_un.S_addr = u32::from_ne_bytes([127, 0, 0, 1]);
                    addr.sin_port = 0;
                    if bind(
                        sock,
                        (&raw const addr).cast::<SOCKADDR>(),
                        i32::try_from(size_of::<SOCKADDR_IN>()).unwrap_or(0),
                    ) == SOCKET_ERROR
                    {
                        return Err("bind() failed".to_owned());
                    }
                    if listen(sock, 128) == SOCKET_ERROR {
                        return Err("listen() failed".to_owned());
                    }
                    let mut bound: SOCKADDR_IN = zeroed();
                    let mut bound_len = i32::try_from(size_of::<SOCKADDR_IN>()).unwrap_or(0);
                    if getsockname(sock, (&raw mut bound).cast::<SOCKADDR>(), &mut bound_len)
                        == SOCKET_ERROR
                    {
                        return Err("getsockname() failed".to_owned());
                    }
                    SetHandleInformation(sock as HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                    let port = u16::from_be(bound.sin_port);
                    if i > 0 {
                        ports_json.push(',');
                        handles_json.push(',');
                    }
                    let key = json_string(name);
                    let _ = write!(ports_json, "{key}:{port}");
                    let _ = write!(handles_json, "{key}:{sock}");
                }
                ports_json.push('}');
                handles_json.push('}');
                cfg.env
                    .insert("LISTEN_FDS".to_owned(), cfg.listeners.len().to_string());
                cfg.env
                    .insert("LISTEN_FDNAMES".to_owned(), cfg.listeners.join(":"));
                cfg.env
                    .insert("CADRE_LOOPBACK_PORTS".to_owned(), ports_json);
                cfg.env
                    .insert("CADRE_LOOPBACK_HANDLES".to_owned(), handles_json);
            }

            let job = CreateJobObjectW(null(), null());
            if job.is_null() {
                return Err(format!("CreateJobObjectW failed: {}", GetLastError()));
            }
            guard.handles.push(job);
            let mut job_info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            job_info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const job_info).cast(),
                u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).unwrap_or(0),
            ) == 0
            {
                return Err(format!(
                    "SetInformationJobObject failed: {}",
                    GetLastError()
                ));
            }

            let mut cap_attr = SID_AND_ATTRIBUTES {
                Sid: null_mut(),
                Attributes: SE_GROUP_ENABLED,
            };
            let mut sec_cap = SECURITY_CAPABILITIES {
                AppContainerSid: guard.app_container_sid,
                Capabilities: null_mut(),
                CapabilityCount: 0,
                Reserved: 0,
            };
            if cfg.online {
                let internet_w = to_wide("S-1-15-3-1");
                if ConvertStringSidToSidW(internet_w.as_ptr(), &mut guard.internet_sid) == 0 {
                    return Err(format!("ConvertStringSidToSidW failed: {}", GetLastError()));
                }
                cap_attr.Sid = guard.internet_sid;
                sec_cap.Capabilities = &raw mut cap_attr;
                sec_cap.CapabilityCount = 1;
            }

            let dup_in = duplicate_inheritable(GetStdHandle(STD_INPUT_HANDLE));
            let dup_out = duplicate_inheritable(GetStdHandle(STD_OUTPUT_HANDLE));
            let dup_err = duplicate_inheritable(GetStdHandle(STD_ERROR_HANDLE));
            for h in [dup_in, dup_out, dup_err] {
                if !h.is_null() {
                    guard.handles.push(h);
                }
            }

            let mut inherit_handles: Vec<HANDLE> = Vec::new();
            for h in [dup_in, dup_out, dup_err] {
                if !h.is_null() {
                    inherit_handles.push(h);
                }
            }
            for &sock in &guard.sockets {
                inherit_handles.push(sock as HANDLE);
            }

            let attr_count = if inherit_handles.is_empty() { 1 } else { 2 };
            let mut attr_size: usize = 0;
            InitializeProcThreadAttributeList(null_mut(), attr_count, 0, &mut attr_size);
            guard.attr_list = vec![0u8; attr_size];
            let attr_list_ptr = guard.attr_list.as_mut_ptr().cast();
            if InitializeProcThreadAttributeList(attr_list_ptr, attr_count, 0, &mut attr_size) == 0
            {
                return Err(format!(
                    "InitializeProcThreadAttributeList failed: {}",
                    GetLastError()
                ));
            }
            guard.attr_list_init = true;

            if UpdateProcThreadAttribute(
                attr_list_ptr,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                (&raw mut sec_cap).cast(),
                size_of::<SECURITY_CAPABILITIES>(),
                null_mut(),
                null_mut(),
            ) == 0
            {
                return Err(format!(
                    "UpdateProcThreadAttribute(SECURITY_CAPABILITIES) failed: {}",
                    GetLastError()
                ));
            }

            if !inherit_handles.is_empty()
                && UpdateProcThreadAttribute(
                    attr_list_ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    inherit_handles.as_ptr().cast(),
                    inherit_handles.len() * size_of::<HANDLE>(),
                    null_mut(),
                    null_mut(),
                ) == 0
            {
                return Err(format!(
                    "UpdateProcThreadAttribute(HANDLE_LIST) failed: {}",
                    GetLastError()
                ));
            }

            let resolved_exe = resolve_executable(&cfg.executable, &cfg.env);
            let exe_lower = Path::new(&resolved_exe)
                .file_name()
                .map_or_default(|n| n.to_string_lossy().to_ascii_lowercase());
            let (launch_exe, cmd_line_str) = if exe_lower == "cmd.exe"
                && cfg.args.len() == 4
                && cfg.args[0].eq_ignore_ascii_case("/d")
                && cfg.args[1].eq_ignore_ascii_case("/s")
                && cfg.args[2].eq_ignore_ascii_case("/c")
            {
                (
                    resolved_exe.clone(),
                    format!("{} /d /s /c \"{}\"", quote_arg(&resolved_exe), cfg.args[3]),
                )
            } else if exe_lower.ends_with(".cmd") || exe_lower.ends_with(".bat") {
                let comspec = env_get_ci(&cfg.env, "ComSpec")
                    .or_else(|| std::env::var("ComSpec").ok())
                    .unwrap_or_else(|| "C:\\Windows\\System32\\cmd.exe".to_owned());
                let mut inner = quote_arg(&resolved_exe);
                for arg in &cfg.args {
                    inner.push(' ');
                    inner.push_str(&quote_arg(arg));
                }
                (
                    comspec.clone(),
                    format!("{} /d /s /c \"{}\"", quote_arg(&comspec), inner),
                )
            } else {
                let mut line = quote_arg(&resolved_exe);
                for arg in &cfg.args {
                    line.push(' ');
                    line.push_str(&quote_arg(arg));
                }
                (resolved_exe.clone(), line)
            };
            let exe_w = to_wide(&launch_exe);
            let mut cmd_line_w = to_wide(&cmd_line_str);
            let cwd_w = to_wide(&cfg.cwd);
            let env_block = build_env_block(&cfg.env);

            let mut si: STARTUPINFOEXW = zeroed();
            si.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap_or(0);
            si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            si.StartupInfo.hStdInput = dup_in;
            si.StartupInfo.hStdOutput = dup_out;
            si.StartupInfo.hStdError = dup_err;
            si.lpAttributeList = attr_list_ptr;

            let mut pi: PROCESS_INFORMATION = zeroed();
            let flags = EXTENDED_STARTUPINFO_PRESENT
                | CREATE_UNICODE_ENVIRONMENT
                | CREATE_SUSPENDED
                | CREATE_NO_WINDOW;
            if CreateProcessW(
                exe_w.as_ptr(),
                cmd_line_w.as_mut_ptr(),
                null(),
                null(),
                i32::from(!inherit_handles.is_empty()),
                flags,
                env_block.as_ptr().cast(),
                cwd_w.as_ptr(),
                &si.StartupInfo,
                &mut pi,
            ) == 0
            {
                return Err(format!(
                    "CreateProcessW failed for {resolved_exe}: {}",
                    GetLastError()
                ));
            }

            guard.handles.push(pi.hThread);
            guard.handles.push(pi.hProcess);

            if AssignProcessToJobObject(job, pi.hProcess) == 0 {
                let err = GetLastError();
                TerminateProcess(pi.hProcess, 1);
                return Err(format!("AssignProcessToJobObject failed: {err}"));
            }
            if ResumeThread(pi.hThread) == u32::MAX {
                let err = GetLastError();
                TerminateProcess(pi.hProcess, 1);
                return Err(format!("ResumeThread failed: {err}"));
            }
            for sock in guard.sockets.drain(..) {
                closesocket(sock);
            }

            if WaitForSingleObject(pi.hProcess, INFINITE) == WAIT_FAILED {
                return Err(format!("WaitForSingleObject failed: {}", GetLastError()));
            }
            let mut exit_code: u32 = 1;
            if GetExitCodeProcess(pi.hProcess, &mut exit_code) == 0 {
                return Ok(1);
            }
            Ok(exit_code.cast_signed())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_arg_follows_windows_createprocess_rules() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("hello world"), "\"hello world\"");
        assert_eq!(quote_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_arg("path\\"), "path\\");
        assert_eq!(quote_arg("path with spaces\\"), "\"path with spaces\\\\\"");
        assert_eq!(quote_arg("a\\\"b"), "\"a\\\\\\\"b\"");
    }

    #[test]
    fn env_get_ci_matches_case_insensitively() {
        let mut env = BTreeMap::new();
        env.insert("Path".to_owned(), "C:\\Windows".to_owned());
        assert_eq!(env_get_ci(&env, "PATH").as_deref(), Some("C:\\Windows"));
        assert_eq!(env_get_ci(&env, "path").as_deref(), Some("C:\\Windows"));
        assert_eq!(env_get_ci(&env, "MISSING"), None);
    }

    #[test]
    fn json_string_escapes_special_chars() {
        assert_eq!(json_string("abc"), "\"abc\"");
        assert_eq!(
            json_string("a\"b\\c\n\r\t\x08\x0C\x01"),
            "\"a\\\"b\\\\c\\n\\r\\t\\b\\f\\u0001\""
        );
    }

    #[test]
    fn is_strictly_inside_any_enforces_boundaries_case_insensitively() {
        let roots = vec!["C:\\Work\\Tree\\".to_owned(), "D:\\Data".to_owned()];
        assert!(is_strictly_inside_any("c:\\work\\tree\\.git", &roots));
        assert!(is_strictly_inside_any(
            "C:\\Work\\Tree\\sub\\file.txt",
            &roots
        ));
        assert!(!is_strictly_inside_any("C:\\Work\\Tree", &roots));
        assert!(!is_strictly_inside_any("C:\\Work\\Tree2\\file.txt", &roots));
        assert!(!is_strictly_inside_any("E:\\Other", &roots));
    }

    #[test]
    fn minimal_roots_deduplicates_nested_and_skipped_paths() {
        let roots = vec![
            "C:\\Work\\Sub".to_owned(),
            "C:\\Work".to_owned(),
            "C:\\Tools\\Node".to_owned(),
            "C:\\Writable\\Child".to_owned(),
        ];
        let skip = vec!["C:\\Writable".to_owned()];
        assert_eq!(
            minimal_roots(&roots, &skip),
            vec!["C:\\Work".to_owned(), "C:\\Tools\\Node".to_owned()]
        );
    }
}
