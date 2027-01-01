use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::driver::partition_writable_roots;
use crate::path::path_is_within;
use crate::policy::ResolvedFsPolicy;

/// Planned NTFS DACL operation for an `AppContainer` SID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppContainerAceKind {
    GrantRead,
    GrantWrite,
    DenyWrite,
}

/// Computes the ordered NTFS ACE operations for `policy` and `scratch_root`.
///
/// Enforces `ResolvedFsPolicy` precedence under Windows NTFS ACL evaluation rules
/// (where an explicit child ALLOW ACE would otherwise override an inherited parent
/// DENY ACE):
/// - Never emits `GrantWrite` for any `write_root` (or `scratch_root`) equal to or
///   nested within a `deny_write_root`; downgrades it to `GrantRead` instead when
///   not already covered by an enclosing effective writable root.
/// - Skips redundant `GrantRead` on paths already covered by an enclosing effective
///   writable root.
/// - Emits `DenyWrite` for every existing `deny_write_root`.
///
/// Compiled on all platforms so policy precedence is unit-tested everywhere.
pub fn plan_appcontainer_aces(
    policy: &ResolvedFsPolicy,
    scratch_root: &Path,
    path_exists: impl Fn(&Path) -> bool,
) -> Vec<(PathBuf, AppContainerAceKind)> {
    let (effective_writes, denied_writes) =
        partition_writable_roots(policy, scratch_root, &path_exists);

    let mut ops: Vec<(PathBuf, AppContainerAceKind)> = Vec::new();
    let mut granted_reads: BTreeSet<PathBuf> = BTreeSet::new();

    for root in policy
        .read_roots
        .iter()
        .filter(|r| path_exists(r))
        .chain(denied_writes.iter())
    {
        let covered_by_write = effective_writes.iter().any(|w| path_is_within(root, w));
        if !covered_by_write && granted_reads.insert(root.clone()) {
            ops.push((root.clone(), AppContainerAceKind::GrantRead));
        }
    }

    for root in effective_writes {
        ops.push((root, AppContainerAceKind::GrantWrite));
    }

    for deny in &policy.deny_write_roots {
        if path_exists(deny) {
            ops.push((deny.clone(), AppContainerAceKind::DenyWrite));
        }
    }

    ops
}

/// Prefix used for every `cadre-sandbox` Windows `AppContainer` profile name.
pub const PROFILE_PREFIX: &str = "cadre-ac-";

/// Formats a deterministic, unique `AppContainer` profile moniker (`<= 64` chars).
pub fn format_profile_name(pid: u32, id: Uuid) -> String {
    format!("{PROFILE_PREFIX}{pid}-{}", id.simple())
}

/// Parses the owning process ID from a `cadre-ac-<pid>-<uuid>` profile name.
pub fn parse_orphan_profile_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(PROFILE_PREFIX)?;
    let (pid_str, suffix) = rest.split_once('-')?;
    if suffix.len() != 32 || !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    pid_str.parse::<u32>().ok()
}

/// Quotes a single argument according to Win32 `CommandLineToArgvW` rules.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0b' | '"'))
    {
        return arg.to_string();
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;

    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..=(backslashes * 2) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }

    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Builds a UTF-16 NUL-terminated Win32 command line for `CreateProcessW`.
pub fn build_windows_command_line(command: &str, args: &[String]) -> Vec<u16> {
    let mut line = quote_windows_arg(command);
    for arg in args {
        line.push(' ');
        line.push_str(&quote_windows_arg(arg));
    }
    line.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Builds a case-insensitively sorted, double-NUL-terminated UTF-16 environment block
/// for `CreateProcessW(..., CREATE_UNICODE_ENVIRONMENT, ...)`.
pub fn build_windows_env_block(env: &BTreeMap<String, String>) -> Vec<u16> {
    let mut entries: Vec<(&str, &str)> =
        env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    entries.sort_by_key(|(a, _)| a.to_ascii_uppercase());

    let mut block: Vec<u16> = Vec::new();
    for (k, v) in entries {
        block.extend(k.encode_utf16());
        block.push(u16::from(b'='));
        block.extend(v.encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// Removes orphaned `cadre-ac-<pid>-*` `AppContainer` profiles left behind by
/// previously crashed host processes.
///
/// Returns the number of orphaned profiles deleted. Always returns `0` on non-Windows hosts.
#[cfg(not(windows))]
pub fn sweep_orphaned_profiles() -> usize {
    0
}

#[cfg(windows)]
pub use win_impl::{spawn_appcontainer, sweep_orphaned_profiles};

#[cfg(windows)]
mod win_impl {
    use std::ffi::c_void;
    use std::fs::File;
    use std::mem::{size_of, size_of_val, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::sync::Once;

    use tokio_util::sync::CancellationToken;
    use tracing::warn;
    use uuid::Uuid;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_SUCCESS, FALSE, HANDLE, HANDLE_FLAG_INHERIT, LocalFree, STILL_ACTIVE,
        SetHandleInformation, TRUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        DENY_ACCESS, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE,
        REVOKE_ACCESS, SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID,
        TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeleteAppContainerProfile,
    };
    use windows_sys::Win32::Security::{
        ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, FreeSid, GetLengthSid, PSID,
        SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT, WinCapabilityInternetClientSid,
        WinCapabilityPrivateNetworkClientServerSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ,
        FILE_GENERIC_WRITE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, WRITE_DAC,
        WRITE_OWNER,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
        RegQueryValueExW,
    };
    use windows_sys::Win32::System::SystemServices::SE_GROUP_ENABLED;
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
        PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
    };

    use super::{
        AppContainerAceKind, build_windows_command_line, build_windows_env_block,
        format_profile_name, parse_orphan_profile_pid, plan_appcontainer_aces,
    };
    use crate::driver::{DriverInvocation, find_in_env_path};
    use crate::error::{Result, SandboxError};
    use crate::process::win_job::{Win32Process, WinJobObject};
    use crate::process::{
        ChildStderr, ChildStdin, ChildStdout, ConfinedChild, TeardownHook, TeardownReason,
    };
    use crate::scratch::InvocationScratch;
    use crate::types::NetworkMode;

    static ORPHAN_SWEEP_ONCE: Once = Once::new();

    const APPCONTAINER_MAPPINGS_KEY: &str = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Mappings";

    /// Read and traverse/execute access granted on `read_roots`.
    const READ_GRANT_MASK: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;

    /// Full file/directory modify access (read, write, execute, delete, delete-child)
    /// explicitly omitting `WRITE_DAC` and `WRITE_OWNER` so confined processes cannot
    /// tamper with ACLs.
    const WRITE_GRANT_MASK: u32 =
        FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE | FILE_DELETE_CHILD;

    /// Explicit write, append, attribute, delete, and ACL-modification bits denied on
    /// `deny_write_roots` (omitting `READ_CONTROL` and `SYNCHRONIZE` so files remain readable).
    const DENY_WRITE_MASK: u32 = FILE_WRITE_DATA
        | FILE_APPEND_DATA
        | FILE_WRITE_EA
        | FILE_WRITE_ATTRIBUTES
        | DELETE
        | FILE_DELETE_CHILD
        | WRITE_DAC
        | WRITE_OWNER;

    /// RAII wrapper around an owned Win32 `HANDLE` that closes it automatically on drop.
    struct OwnedHandle(HANDLE);

    impl OwnedHandle {
        fn new(handle: HANDLE) -> Self {
            Self(handle)
        }

        fn raw(&self) -> HANDLE {
            self.0
        }

        fn into_raw(mut self) -> HANDLE {
            let h = self.0;
            self.0 = null_mut();
            h
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Closing owned Win32 handle.
                unsafe {
                    CloseHandle(self.0);
                }
                self.0 = null_mut();
            }
        }
    }

    struct PipePair {
        read: OwnedHandle,
        write: OwnedHandle,
    }

    /// RAII wrapper around a Win32 `PROC_THREAD_ATTRIBUTE_LIST` ensuring
    /// `DeleteProcThreadAttributeList` always runs on scope exit.
    struct ProcThreadAttrList {
        _buf: Vec<usize>,
        ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
    }

    impl ProcThreadAttrList {
        fn new(attribute_count: u32) -> Result<Self> {
            let mut attr_size: usize = 0;
            // SAFETY: First call queries required byte size.
            unsafe {
                InitializeProcThreadAttributeList(
                    null_mut(),
                    attribute_count,
                    0,
                    &raw mut attr_size,
                );
            }
            let words = attr_size.div_ceil(size_of::<usize>()).max(8);
            let mut buf = vec![0usize; words];
            let ptr: LPPROC_THREAD_ATTRIBUTE_LIST = buf.as_mut_ptr().cast::<c_void>();

            // SAFETY: `buf` is pointer-aligned and holds at least `attr_size` bytes.
            let ok = unsafe {
                InitializeProcThreadAttributeList(ptr, attribute_count, 0, &raw mut attr_size)
            };
            if ok == 0 {
                return Err(SandboxError::io(
                    "InitializeProcThreadAttributeList failed",
                    &std::io::Error::last_os_error(),
                ));
            }
            Ok(Self { _buf: buf, ptr })
        }

        fn update(&mut self, attribute: u32, value: *const c_void, size: usize) -> Result<()> {
            // SAFETY: `self.ptr` is an initialized attribute list; caller keeps `value` alive.
            let ok = unsafe {
                UpdateProcThreadAttribute(
                    self.ptr,
                    0,
                    attribute as usize,
                    value,
                    size,
                    null_mut(),
                    null(),
                )
            };
            if ok == 0 {
                return Err(SandboxError::io(
                    "UpdateProcThreadAttribute failed",
                    &std::io::Error::last_os_error(),
                ));
            }
            Ok(())
        }

        fn as_ptr(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
            self.ptr
        }
    }

    impl Drop for ProcThreadAttrList {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: Deleting initialized attribute list while `_buf` is still alive.
                unsafe {
                    DeleteProcThreadAttributeList(self.ptr);
                }
                self.ptr = null_mut();
            }
        }
    }

    #[derive(Debug)]
    struct AppContainerTeardown {
        profile_name: String,
        sid_bytes: Vec<u8>,
        modified_paths: Vec<PathBuf>,
    }

    impl TeardownHook for AppContainerTeardown {
        fn teardown(&self, _reason: TeardownReason) {
            let sid_ptr: PSID = self.sid_bytes.as_ptr().cast_mut().cast::<c_void>();
            for path in &self.modified_paths {
                if let Err(err) = apply_sid_ace(path, sid_ptr, REVOKE_ACCESS, 0) {
                    warn!(
                        path = %path.display(),
                        profile = %self.profile_name,
                        error = %err,
                        "failed to revoke AppContainer ACE during teardown"
                    );
                }
            }
            let wide_name = to_wide_nul(&self.profile_name);
            // SAFETY: `wide_name` is a valid NUL-terminated UTF-16 profile moniker.
            let hr = unsafe { DeleteAppContainerProfile(wide_name.as_ptr()) };
            if hr < 0 {
                warn!(
                    profile = %self.profile_name,
                    hresult = hr,
                    "DeleteAppContainerProfile returned failure during teardown"
                );
            }
        }
    }

    /// Scans the current user's `AppContainer` registry mappings for `cadre-ac-<pid>-*`
    /// profiles whose owning PID has exited and deletes them.
    pub fn sweep_orphaned_profiles() -> usize {
        let key_wide = to_wide_nul(APPCONTAINER_MAPPINGS_KEY);
        let mut hkey: HKEY = null_mut();
        // SAFETY: Opening HKCU read-only registry key.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                key_wide.as_ptr(),
                0,
                KEY_READ,
                &raw mut hkey,
            )
        };
        if status != ERROR_SUCCESS {
            return 0;
        }

        // Collect all orphaned monikers first before mutating the registry key so
        // deleting a subkey never shifts subsequent indices during enumeration.
        let mut orphaned_monikers = Vec::new();
        let mut index = 0u32;
        let mut name_buf = [0u16; 256];

        loop {
            let mut name_len = u32::try_from(name_buf.len()).unwrap_or(256);
            // SAFETY: Enumerating subkeys under open `hkey`.
            let rc = unsafe {
                RegEnumKeyExW(
                    hkey,
                    index,
                    name_buf.as_mut_ptr(),
                    &raw mut name_len,
                    null(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            };
            if rc != ERROR_SUCCESS {
                break;
            }
            index += 1;

            let subkey_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            if let Some(moniker) = read_moniker_value(hkey, &subkey_name)
                && let Some(pid) = parse_orphan_profile_pid(&moniker)
                && !is_pid_alive(pid)
            {
                orphaned_monikers.push(moniker);
            }
        }

        // SAFETY: Closing opened registry key before deleting profiles.
        unsafe {
            RegCloseKey(hkey);
        }

        let mut deleted = 0usize;
        for moniker in orphaned_monikers {
            let wide = to_wide_nul(&moniker);
            // SAFETY: Deleting orphaned profile for dead PID.
            if unsafe { DeleteAppContainerProfile(wide.as_ptr()) } >= 0 {
                deleted += 1;
            }
        }
        deleted
    }

    fn read_moniker_value(parent: HKEY, subkey: &str) -> Option<String> {
        let sub_wide = to_wide_nul(subkey);
        let mut child: HKEY = null_mut();
        // SAFETY: Opening child subkey read-only.
        if unsafe { RegOpenKeyExW(parent, sub_wide.as_ptr(), 0, KEY_READ, &raw mut child) }
            != ERROR_SUCCESS
        {
            return None;
        }

        let value_name = to_wide_nul("Moniker");
        let mut buf = [0u16; 256];
        let mut byte_len = u32::try_from(buf.len() * 2).unwrap_or(512);
        // SAFETY: Querying REG_SZ `Moniker` value.
        let rc = unsafe {
            RegQueryValueExW(
                child,
                value_name.as_ptr(),
                null(),
                null_mut(),
                buf.as_mut_ptr().cast::<u8>(),
                &raw mut byte_len,
            )
        };
        // SAFETY: Closing child registry key.
        unsafe {
            RegCloseKey(child);
        }
        if rc != ERROR_SUCCESS {
            return None;
        }

        let u16_len = (byte_len as usize) / 2;
        let trimmed = buf[..u16_len.min(buf.len())]
            .iter()
            .take_while(|&&c| c != 0)
            .copied()
            .collect::<Vec<u16>>();
        Some(String::from_utf16_lossy(&trimmed))
    }

    fn is_pid_alive(pid: u32) -> bool {
        // SAFETY: Querying process liveness with minimal rights.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
        if handle.is_null() {
            return false;
        }
        let mut exit_code = 0u32;
        // SAFETY: `handle` is valid.
        let ok = unsafe { GetExitCodeProcess(handle, &raw mut exit_code) };
        // SAFETY: Closing temporary query handle.
        unsafe {
            CloseHandle(handle);
        }
        ok != 0 && exit_code == STILL_ACTIVE.cast_unsigned()
    }

    pub(crate) fn spawn_appcontainer(
        invocation: &DriverInvocation,
        scratch: InvocationScratch,
        cancel: CancellationToken,
    ) -> Result<ConfinedChild> {
        ORPHAN_SWEEP_ONCE.call_once(|| {
            let _ = sweep_orphaned_profiles();
        });

        let profile_name = format_profile_name(std::process::id(), Uuid::new_v4());
        let sid_bytes = create_profile_sid(&profile_name)?;
        let sid_ptr: PSID = sid_bytes.as_ptr().cast_mut().cast::<c_void>();

        let mut modified_paths = Vec::new();
        let setup_res = apply_policy_aces(invocation, scratch.root(), sid_ptr, &mut modified_paths);
        if let Err(err) = setup_res {
            let cleanup = AppContainerTeardown {
                profile_name,
                sid_bytes,
                modified_paths,
            };
            cleanup.teardown(TeardownReason::Forced);
            return Err(err);
        }

        let teardown = AppContainerTeardown {
            profile_name,
            sid_bytes: sid_bytes.clone(),
            modified_paths,
        };

        let spawn_result = spawn_in_appcontainer(invocation, &sid_bytes);
        let (process, job, stdin, stdout, stderr) = match spawn_result {
            Ok(parts) => parts,
            Err(err) => {
                teardown.teardown(TeardownReason::Forced);
                return Err(err);
            }
        };

        Ok(ConfinedChild::from_win32_process(
            process,
            job,
            stdin,
            stdout,
            stderr,
            scratch,
            Some(Box::new(teardown)),
            cancel,
            invocation.timeout_policy,
        ))
    }

    fn create_profile_sid(profile_name: &str) -> Result<Vec<u8>> {
        let wide_name = to_wide_nul(profile_name);
        let wide_desc = to_wide_nul("CADRE ephemeral sandbox AppContainer");
        let mut sid: PSID = null_mut();

        // SAFETY: Valid NUL-terminated UTF-16 profile arguments.
        let hr = unsafe {
            CreateAppContainerProfile(
                wide_name.as_ptr(),
                wide_name.as_ptr(),
                wide_desc.as_ptr(),
                null(),
                0,
                &raw mut sid,
            )
        };
        if hr < 0 || sid.is_null() {
            return Err(SandboxError::driver_error(format!(
                "CreateAppContainerProfile failed (HRESULT=0x{hr:08x})"
            )));
        }

        // SAFETY: `sid` was allocated by `CreateAppContainerProfile`.
        let len = unsafe { GetLengthSid(sid) } as usize;
        // SAFETY: `sid` points to `len` valid bytes.
        let bytes = unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), len) }.to_vec();
        // SAFETY: Releasing Win32-allocated SID buffer.
        unsafe {
            FreeSid(sid);
        }
        Ok(bytes)
    }

    fn apply_policy_aces(
        invocation: &DriverInvocation,
        scratch_root: &Path,
        sid: PSID,
        modified: &mut Vec<PathBuf>,
    ) -> Result<()> {
        for (path, kind) in
            plan_appcontainer_aces(&invocation.fs_policy, scratch_root, Path::exists)
        {
            let (mode, mask) = match kind {
                AppContainerAceKind::GrantRead => (GRANT_ACCESS, READ_GRANT_MASK),
                AppContainerAceKind::GrantWrite => (GRANT_ACCESS, WRITE_GRANT_MASK),
                AppContainerAceKind::DenyWrite => (DENY_ACCESS, DENY_WRITE_MASK),
            };
            apply_sid_ace(&path, sid, mode, mask)?;
            record_modified(modified, &path);
        }
        Ok(())
    }

    fn record_modified(modified: &mut Vec<PathBuf>, path: &Path) {
        if !modified.iter().any(|existing| existing == path) {
            modified.push(path.to_path_buf());
        }
    }

    fn apply_sid_ace(path: &Path, sid: PSID, mode: i32, permissions: u32) -> Result<()> {
        let wide_path = path_to_wide_nul(path);
        let mut old_dacl: *mut ACL = null_mut();
        let mut sd: *mut c_void = null_mut();

        // SAFETY: Reading existing DACL for `path`.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                wide_path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &raw mut old_dacl,
                null_mut(),
                &raw mut sd,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(SandboxError::driver_error(format!(
                "GetNamedSecurityInfoW failed on {} (code={rc})",
                path.display()
            )));
        }

        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: permissions,
            grfAccessMode: mode,
            grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: sid.cast::<u16>(),
            },
        };

        let mut new_dacl: *mut ACL = null_mut();
        // SAFETY: Creating updated DACL from `old_dacl` + single explicit ACE.
        let acl_rc =
            unsafe { SetEntriesInAclW(1, &raw const ea, old_dacl.cast_const(), &raw mut new_dacl) };
        if acl_rc != ERROR_SUCCESS {
            // SAFETY: Freeing security descriptor allocated by `GetNamedSecurityInfoW`.
            unsafe {
                LocalFree(sd);
            }
            return Err(SandboxError::driver_error(format!(
                "SetEntriesInAclW failed on {} (code={acl_rc})",
                path.display()
            )));
        }

        // SAFETY: Applying updated DACL to `path`.
        let set_rc = unsafe {
            SetNamedSecurityInfoW(
                wide_path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                new_dacl.cast_const(),
                null_mut(),
            )
        };

        // SAFETY: Releasing Win32-allocated buffers.
        unsafe {
            LocalFree(new_dacl.cast::<c_void>());
            LocalFree(sd);
        }

        if set_rc != ERROR_SUCCESS {
            return Err(SandboxError::driver_error(format!(
                "SetNamedSecurityInfoW failed on {} (code={set_rc})",
                path.display()
            )));
        }
        Ok(())
    }

    fn build_network_capabilities(network: NetworkMode) -> Result<Vec<Vec<u8>>> {
        if network == NetworkMode::None {
            return Ok(Vec::new());
        }

        let mut sids = Vec::with_capacity(2);
        for well_known in [
            WinCapabilityInternetClientSid,
            WinCapabilityPrivateNetworkClientServerSid,
        ] {
            let mut buf = vec![0u8; 68];
            let mut size = u32::try_from(buf.len()).unwrap_or(68);
            // SAFETY: Populating well-known capability SID into `buf`.
            let ok = unsafe {
                CreateWellKnownSid(
                    well_known,
                    null_mut(),
                    buf.as_mut_ptr().cast::<c_void>(),
                    &raw mut size,
                )
            };
            if ok == 0 {
                return Err(SandboxError::io(
                    "CreateWellKnownSid failed",
                    &std::io::Error::last_os_error(),
                ));
            }
            buf.truncate(size as usize);
            sids.push(buf);
        }
        Ok(sids)
    }

    fn create_inheritable_pipe(child_reads: bool) -> Result<PipePair> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: TRUE,
        };
        let mut read_h: HANDLE = null_mut();
        let mut write_h: HANDLE = null_mut();

        // SAFETY: Creating anonymous pipe pair.
        let ok = unsafe { CreatePipe(&raw mut read_h, &raw mut write_h, &raw const sa, 0) };
        if ok == 0 {
            return Err(SandboxError::io(
                "CreatePipe failed",
                &std::io::Error::last_os_error(),
            ));
        }

        let pair = PipePair {
            read: OwnedHandle::new(read_h),
            write: OwnedHandle::new(write_h),
        };

        // Prevent the parent's end from being inherited by the child process.
        let parent_end = if child_reads {
            pair.write.raw()
        } else {
            pair.read.raw()
        };
        // SAFETY: Clearing inherit flag on parent's pipe handle; `PipePair` closes both on error.
        if unsafe { SetHandleInformation(parent_end, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(SandboxError::io(
                "SetHandleInformation failed",
                &std::io::Error::last_os_error(),
            ));
        }

        Ok(pair)
    }

    #[allow(clippy::type_complexity)]
    fn spawn_in_appcontainer(
        invocation: &DriverInvocation,
        sid_bytes: &[u8],
    ) -> Result<(
        Win32Process,
        WinJobObject,
        Option<ChildStdin>,
        Option<ChildStdout>,
        Option<ChildStderr>,
    )> {
        let resolved_cmd = find_in_env_path(&invocation.command, &invocation.env).map_or_else(
            || invocation.command.clone(),
            |p| p.to_string_lossy().into_owned(),
        );

        let mut cmdline = build_windows_command_line(&resolved_cmd, &invocation.args);
        let env_block = build_windows_env_block(&invocation.env);
        let cwd_wide = path_to_wide_nul(&invocation.cwd);

        let cap_sids = build_network_capabilities(invocation.network)?;
        let mut cap_attrs: Vec<SID_AND_ATTRIBUTES> = cap_sids
            .iter()
            .map(|buf| SID_AND_ATTRIBUTES {
                Sid: buf.as_ptr().cast_mut().cast::<c_void>(),
                Attributes: SE_GROUP_ENABLED.cast_unsigned(),
            })
            .collect();

        let sec_caps = SECURITY_CAPABILITIES {
            AppContainerSid: sid_bytes.as_ptr().cast_mut().cast::<c_void>(),
            Capabilities: if cap_attrs.is_empty() {
                null_mut()
            } else {
                cap_attrs.as_mut_ptr()
            },
            CapabilityCount: u32::try_from(cap_attrs.len()).unwrap_or(0),
            Reserved: 0,
        };

        let stdin_pipe = create_inheritable_pipe(true)?;
        let stdout_pipe = create_inheritable_pipe(false)?;
        let stderr_pipe = create_inheritable_pipe(false)?;

        // Explicitly whitelist ONLY this child's three stdio handles so concurrent
        // spawns cannot inherit each other's pipe handles.
        let inherit_handles: [HANDLE; 3] = [
            stdin_pipe.read.raw(),
            stdout_pipe.write.raw(),
            stderr_pipe.write.raw(),
        ];

        let mut attr_list = ProcThreadAttrList::new(2)?;
        attr_list.update(
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
            (&raw const sec_caps).cast::<c_void>(),
            size_of::<SECURITY_CAPABILITIES>(),
        )?;
        attr_list.update(
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            inherit_handles.as_ptr().cast::<c_void>(),
            size_of_val(&inherit_handles),
        )?;

        let (process_handle, thread_handle, pid) = create_suspended_process(
            &mut cmdline,
            &env_block,
            &cwd_wide,
            &stdin_pipe,
            &stdout_pipe,
            &stderr_pipe,
            &attr_list,
        )?;

        // Drop attribute list and child-side pipe ends in the parent immediately.
        drop(attr_list);
        drop(stdin_pipe.read);
        drop(stdout_pipe.write);
        drop(stderr_pipe.write);

        let job = attach_job_and_resume(&process_handle, thread_handle)?;
        let (stdin, stdout, stderr) = wrap_parent_stdio(
            invocation.pipe_stdin,
            stdin_pipe.write,
            stdout_pipe.read,
            stderr_pipe.read,
        );

        Ok((
            Win32Process::new(process_handle.into_raw(), pid),
            job,
            stdin,
            stdout,
            stderr,
        ))
    }

    fn attach_job_and_resume(
        process_handle: &OwnedHandle,
        thread_handle: OwnedHandle,
    ) -> Result<WinJobObject> {
        // Attach to a `KILL_ON_JOB_CLOSE` Job Object before resuming the primary thread.
        let job = match WinJobObject::create()
            .and_then(|j| j.assign_raw_handle(process_handle.raw()).map(|()| j))
        {
            Ok(job) => job,
            Err(err) => {
                // SAFETY: Terminating suspended child; `OwnedHandle`s close all handles on drop.
                unsafe {
                    TerminateProcess(process_handle.raw(), 1);
                }
                return Err(err);
            }
        };

        // SAFETY: Resuming suspended primary thread; `thread_handle` closes on drop.
        unsafe {
            ResumeThread(thread_handle.raw());
        }
        drop(thread_handle);
        Ok(job)
    }

    fn wrap_parent_stdio(
        pipe_stdin: bool,
        stdin_w: OwnedHandle,
        stdout_r: OwnedHandle,
        stderr_r: OwnedHandle,
    ) -> (Option<ChildStdin>, Option<ChildStdout>, Option<ChildStderr>) {
        let stdin = if pipe_stdin {
            // SAFETY: `stdin_w` is an owned valid Win32 handle.
            let file = unsafe { File::from_raw_handle(stdin_w.into_raw()) };
            Some(ChildStdin::from_raw_file(file))
        } else {
            // Dropping `stdin_w` sends EOF to the child immediately.
            drop(stdin_w);
            None
        };
        // SAFETY: `stdout_r` and `stderr_r` are owned valid Win32 handles.
        let stdout = Some(ChildStdout::from_raw_file(unsafe {
            File::from_raw_handle(stdout_r.into_raw())
        }));
        let stderr = Some(ChildStderr::from_raw_file(unsafe {
            File::from_raw_handle(stderr_r.into_raw())
        }));
        (stdin, stdout, stderr)
    }

    fn create_suspended_process(
        cmdline: &mut [u16],
        env_block: &[u16],
        cwd_wide: &[u16],
        stdin_pipe: &PipePair,
        stdout_pipe: &PipePair,
        stderr_pipe: &PipePair,
        attr_list: &ProcThreadAttrList,
    ) -> Result<(OwnedHandle, OwnedHandle, u32)> {
        // SAFETY: Zero-initialized Win32 POD structs.
        let mut si: STARTUPINFOEXW = unsafe { zeroed() };
        si.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap_or(0);
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = stdin_pipe.read.raw();
        si.StartupInfo.hStdOutput = stdout_pipe.write.raw();
        si.StartupInfo.hStdError = stderr_pipe.write.raw();
        si.lpAttributeList = attr_list.as_ptr();

        // SAFETY: Zero-initialized Win32 POD struct.
        let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };
        let flags = CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;

        // SAFETY: All pointers remain valid for the duration of `CreateProcessW`.
        let created = unsafe {
            CreateProcessW(
                null(),
                cmdline.as_mut_ptr(),
                null(),
                null(),
                TRUE,
                flags,
                env_block.as_ptr().cast::<c_void>(),
                cwd_wide.as_ptr(),
                &raw const si.StartupInfo,
                &raw mut pi,
            )
        };

        if created == 0 {
            return Err(SandboxError::spawn_failed(format!(
                "AppContainer CreateProcessW failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        Ok((
            OwnedHandle::new(pi.hProcess),
            OwnedHandle::new(pi.hThread),
            pi.dwProcessId,
        ))
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn path_to_wide_nul(p: &Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_name_format_and_orphan_pid_parsing() {
        let id = Uuid::new_v4();
        let name = format_profile_name(42_123, id);
        assert!(name.starts_with("cadre-ac-42123-"));
        assert!(
            name.len() <= 64,
            "AppContainer profile name exceeds 64 chars"
        );
        assert_eq!(parse_orphan_profile_pid(&name), Some(42_123));

        assert_eq!(parse_orphan_profile_pid("other-prefix-123-abc"), None);
        assert_eq!(parse_orphan_profile_pid("cadre-ac-notapid-0000"), None);
        assert_eq!(parse_orphan_profile_pid("cadre-ac-123-short"), None);
    }

    #[test]
    fn windows_command_line_quoting_matches_argv_rules() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg("two words"), "\"two words\"");
        assert_eq!(quote_windows_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(
            quote_windows_arg(r"C:\path with space\"),
            r#""C:\path with space\\""#
        );

        let wide =
            build_windows_command_line("cmd.exe", &["/C".to_string(), "echo hi".to_string()]);
        assert_eq!(wide.last(), Some(&0));
        let decoded = String::from_utf16_lossy(&wide[..wide.len() - 1]);
        assert_eq!(decoded, r#"cmd.exe /C "echo hi""#);
    }

    #[test]
    fn windows_env_block_is_sorted_and_double_nul_terminated() {
        let env = BTreeMap::from([
            ("zeta".to_string(), "2".to_string()),
            ("ALPHA".to_string(), "1".to_string()),
        ]);
        let block = build_windows_env_block(&env);
        assert!(block.ends_with(&[0, 0]));
        let text = String::from_utf16_lossy(&block[..block.len() - 2]);
        assert_eq!(text, "ALPHA=1\0zeta=2");
    }

    #[test]
    fn appcontainer_ace_plan_never_grants_write_under_deny_write_root() {
        use crate::types::FsPolicy;

        let policy = ResolvedFsPolicy::resolve(
            &FsPolicy {
                read_roots: vec![PathBuf::from("/data"), PathBuf::from("/workspace/fixtures")],
                write_roots: vec![
                    PathBuf::from("/workspace"),
                    PathBuf::from("/workspace/.git/hooks"),
                    PathBuf::from("/standalone-denied/sub"),
                    PathBuf::from("/exact-denied"),
                ],
                deny_write_roots: vec![
                    PathBuf::from("/workspace/.git"),
                    PathBuf::from("/standalone-denied"),
                    PathBuf::from("/exact-denied"),
                ],
            },
            &[],
        )
        .unwrap();

        let scratch = PathBuf::from("/scratch/inv-1");
        let plan = plan_appcontainer_aces(&policy, &scratch, |_| true);

        // No path inside a deny_write_root may EVER receive GrantWrite (would override
        // inherited parent DENY ACE under Windows NTFS ACL precedence).
        assert!(!plan.contains(&(
            PathBuf::from("/workspace/.git/hooks"),
            AppContainerAceKind::GrantWrite
        )));
        assert!(!plan.contains(&(
            PathBuf::from("/standalone-denied/sub"),
            AppContainerAceKind::GrantWrite
        )));
        assert!(!plan.contains(&(
            PathBuf::from("/exact-denied"),
            AppContainerAceKind::GrantWrite
        )));

        // Standalone/exact denied write_roots retain read access via GrantRead.
        assert!(plan.contains(&(
            PathBuf::from("/standalone-denied/sub"),
            AppContainerAceKind::GrantRead
        )));
        assert!(plan.contains(&(
            PathBuf::from("/exact-denied"),
            AppContainerAceKind::GrantRead
        )));

        // Enclosing writable root and scratch keep GrantWrite, while nested read_root
        // skips redundant GrantRead.
        assert!(plan.contains(&(PathBuf::from("/workspace"), AppContainerAceKind::GrantWrite)));
        assert!(plan.contains(&(scratch, AppContainerAceKind::GrantWrite)));
        assert!(!plan.contains(&(
            PathBuf::from("/workspace/fixtures"),
            AppContainerAceKind::GrantRead
        )));

        // Unrelated read_root gets GrantRead and all deny_write_roots get DenyWrite.
        assert!(plan.contains(&(PathBuf::from("/data"), AppContainerAceKind::GrantRead)));
        assert!(plan.contains(&(
            PathBuf::from("/workspace/.git"),
            AppContainerAceKind::DenyWrite
        )));
        assert!(plan.contains(&(
            PathBuf::from("/standalone-denied"),
            AppContainerAceKind::DenyWrite
        )));
        assert!(plan.contains(&(
            PathBuf::from("/exact-denied"),
            AppContainerAceKind::DenyWrite
        )));
    }
}
