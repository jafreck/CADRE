use std::collections::BTreeMap;

use uuid::Uuid;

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
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::sync::Once;

    use tokio_util::sync::CancellationToken;
    use tracing::warn;
    use uuid::Uuid;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, FALSE, GENERIC_ALL, GENERIC_EXECUTE,
        GENERIC_READ, GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT, LocalFree, SECURITY_ATTRIBUTES,
        STILL_ACTIVE, SetHandleInformation, TRUE,
    };
    use windows_sys::Win32::Security::Authorization::{
        DENY_ACCESS, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, REVOKE_ACCESS,
        SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID,
        TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeleteAppContainerProfile,
    };
    use windows_sys::Win32::Security::{
        ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, FreeSid, GetLengthSid, PSID,
        SE_PRIVILEGE_ENABLED, SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT, WinCapabilityInternetClientSid,
        WinCapabilityPrivateNetworkClientServerSid,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
        RegQueryValueExW,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess,
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
        TerminateProcess, UpdateProcThreadAttribute,
    };

    use super::{
        build_windows_command_line, build_windows_env_block, format_profile_name,
        parse_orphan_profile_pid,
    };
    use crate::driver::{DriverInvocation, find_in_path};
    use crate::error::{Result, SandboxError};
    use crate::process::win_job::{Win32Process, WinJobObject};
    use crate::process::{
        ChildStderr, ChildStdin, ChildStdout, ConfinedChild, TeardownHook, TeardownReason,
    };
    use crate::scratch::InvocationScratch;
    use crate::types::NetworkMode;

    static ORPHAN_SWEEP_ONCE: Once = Once::new();

    const APPCONTAINER_MAPPINGS_KEY: &str = r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Mappings";

    #[derive(Debug)]
    struct AppContainerTeardown {
        profile_name: String,
        sid_bytes: Vec<u8>,
        modified_paths: Vec<PathBuf>,
    }

    impl TeardownHook for AppContainerTeardown {
        fn teardown(&self, _reason: TeardownReason) {
            let sid_ptr = self.sid_bytes.as_ptr() as PSID;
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

        let mut deleted = 0usize;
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
                    null_mut(),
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
                let wide = to_wide_nul(&moniker);
                // SAFETY: Deleting orphaned profile for dead PID.
                if unsafe { DeleteAppContainerProfile(wide.as_ptr()) } >= 0 {
                    deleted += 1;
                }
            }
        }

        // SAFETY: Closing opened registry key.
        unsafe {
            RegCloseKey(hkey);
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
                null_mut(),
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
        ok != 0 && exit_code == STILL_ACTIVE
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
        let sid_ptr = sid_bytes.as_ptr() as PSID;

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
        for root in &invocation.fs_policy.read_roots {
            if root.exists() {
                apply_sid_ace(root, sid, GRANT_ACCESS, GENERIC_READ | GENERIC_EXECUTE)?;
                modified.push(root.clone());
            }
        }
        for root in &invocation.fs_policy.write_roots {
            if root.exists() {
                apply_sid_ace(root, sid, GRANT_ACCESS, GENERIC_ALL)?;
                modified.push(root.clone());
            }
        }
        apply_sid_ace(scratch_root, sid, GRANT_ACCESS, GENERIC_ALL)?;
        modified.push(scratch_root.to_path_buf());

        for deny in &invocation.fs_policy.deny_write_roots {
            if deny.exists() {
                apply_sid_ace(deny, sid, DENY_ACCESS, GENERIC_WRITE)?;
                modified.push(deny.clone());
            }
        }
        Ok(())
    }

    fn apply_sid_ace(path: &Path, sid: PSID, mode: i32, permissions: u32) -> Result<()> {
        let mut wide_path = path_to_wide_nul(path);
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
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: sid.cast::<u16>(),
            },
        };

        let mut new_dacl: *mut ACL = null_mut();
        // SAFETY: Creating updated DACL from `old_dacl` + single explicit ACE.
        let acl_rc = unsafe { SetEntriesInAclW(1, &raw const ea, old_dacl, &raw mut new_dacl) };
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
                wide_path.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                new_dacl,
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

    fn create_inheritable_pipe(child_reads: bool) -> Result<(HANDLE, HANDLE)> {
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: TRUE,
        };
        let mut read_h: HANDLE = null_mut();
        let mut write_h: HANDLE = null_mut();

        // SAFETY: Creating anonymous pipe pair.
        let ok = unsafe { CreatePipe(&raw mut read_h, &raw mut write_h, &raw mut sa, 0) };
        if ok == 0 {
            return Err(SandboxError::io(
                "CreatePipe failed",
                &std::io::Error::last_os_error(),
            ));
        }

        // Prevent the parent's end from being inherited by the child process.
        let parent_end = if child_reads { write_h } else { read_h };
        // SAFETY: Clearing inherit flag on parent's pipe handle.
        if unsafe { SetHandleInformation(parent_end, HANDLE_FLAG_INHERIT, 0) } == 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: Closing pipe handles on error.
            unsafe {
                CloseHandle(read_h);
                CloseHandle(write_h);
            }
            return Err(SandboxError::io("SetHandleInformation failed", &err));
        }

        Ok((read_h, write_h))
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
        let resolved_cmd = find_in_path(&invocation.command)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| invocation.command.clone());

        let mut cmdline = build_windows_command_line(&resolved_cmd, &invocation.args);
        let mut env_block = build_windows_env_block(&invocation.env);
        let cwd_wide = path_to_wide_nul(&invocation.cwd);

        let cap_sids = build_network_capabilities(invocation.network)?;
        let mut cap_attrs: Vec<SID_AND_ATTRIBUTES> = cap_sids
            .iter()
            .map(|buf| SID_AND_ATTRIBUTES {
                Sid: buf.as_ptr() as PSID,
                Attributes: SE_PRIVILEGE_ENABLED,
            })
            .collect();

        let mut sec_caps = SECURITY_CAPABILITIES {
            AppContainerSid: sid_bytes.as_ptr() as PSID,
            Capabilities: if cap_attrs.is_empty() {
                null_mut()
            } else {
                cap_attrs.as_mut_ptr()
            },
            CapabilityCount: u32::try_from(cap_attrs.len()).unwrap_or(0),
            Reserved: 0,
        };

        // Allocate and populate the PROC_THREAD_ATTRIBUTE_LIST for SECURITY_CAPABILITIES.
        let mut attr_size: usize = 0;
        // SAFETY: First call queries required byte size.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &raw mut attr_size);
        }
        let mut attr_buf = vec![0u8; attr_size.max(64)];
        let attr_list = attr_buf.as_mut_ptr().cast::<c_void>() as LPPROC_THREAD_ATTRIBUTE_LIST;

        // SAFETY: `attr_buf` has at least `attr_size` bytes.
        if unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &raw mut attr_size) } == 0 {
            return Err(SandboxError::io(
                "InitializeProcThreadAttributeList failed",
                &std::io::Error::last_os_error(),
            ));
        }

        // SAFETY: `sec_caps` stays alive through `CreateProcessW`.
        let upd_ok = unsafe {
            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                (&raw mut sec_caps).cast::<c_void>(),
                size_of::<SECURITY_CAPABILITIES>(),
                null_mut(),
                null_mut(),
            )
        };
        if upd_ok == 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: Cleaning up initialized attribute list.
            unsafe {
                DeleteProcThreadAttributeList(attr_list);
            }
            return Err(SandboxError::io("UpdateProcThreadAttribute failed", &err));
        }

        let (stdin_r, stdin_w) = create_inheritable_pipe(true)?;
        let (stdout_r, stdout_w) = create_inheritable_pipe(false)?;
        let (stderr_r, stderr_w) = create_inheritable_pipe(false)?;

        // SAFETY: Zero-initialized Win32 POD structs.
        let mut si: STARTUPINFOEXW = unsafe { zeroed() };
        si.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap_or(0);
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = stdin_r;
        si.StartupInfo.hStdOutput = stdout_w;
        si.StartupInfo.hStdError = stderr_w;
        si.lpAttributeList = attr_list;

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
                env_block.as_mut_ptr().cast::<c_void>(),
                cwd_wide.as_ptr(),
                &raw const si.StartupInfo,
                &raw mut pi,
            )
        };

        // Close child-side pipe handles in the parent immediately.
        // SAFETY: Closing child pipe ends and deleting attribute list.
        unsafe {
            DeleteProcThreadAttributeList(attr_list);
            CloseHandle(stdin_r);
            CloseHandle(stdout_w);
            CloseHandle(stderr_w);
        }

        if created == 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: Closing parent pipe ends on launch failure.
            unsafe {
                CloseHandle(stdin_w);
                CloseHandle(stdout_r);
                CloseHandle(stderr_r);
            }
            return Err(SandboxError::spawn_failed(format!(
                "AppContainer CreateProcessW failed: {err}"
            )));
        }

        // Attach to a `KILL_ON_JOB_CLOSE` Job Object before resuming the primary thread.
        let job = match WinJobObject::create()
            .and_then(|j| j.assign_raw_handle(pi.hProcess).map(|()| j))
        {
            Ok(job) => job,
            Err(err) => {
                // SAFETY: Terminating suspended child and closing all handles on failure.
                unsafe {
                    TerminateProcess(pi.hProcess, 1);
                    CloseHandle(pi.hThread);
                    CloseHandle(pi.hProcess);
                    CloseHandle(stdin_w);
                    CloseHandle(stdout_r);
                    CloseHandle(stderr_r);
                }
                return Err(err);
            }
        };

        // SAFETY: Resuming suspended primary thread and closing thread handle.
        unsafe {
            ResumeThread(pi.hThread);
            CloseHandle(pi.hThread);
        }

        let stdin = if invocation.pipe_stdin {
            // SAFETY: `stdin_w` is an owned valid Win32 handle.
            let file = unsafe { File::from_raw_handle(stdin_w) };
            Some(ChildStdin::from_raw_file(file))
        } else {
            // SAFETY: Caller requested no stdin; closing write end sends EOF immediately.
            unsafe {
                CloseHandle(stdin_w);
            }
            None
        };
        // SAFETY: `stdout_r` and `stderr_r` are owned valid Win32 handles.
        let stdout = Some(ChildStdout::from_raw_file(unsafe {
            File::from_raw_handle(stdout_r)
        }));
        let stderr = Some(ChildStderr::from_raw_file(unsafe {
            File::from_raw_handle(stderr_r)
        }));

        Ok((
            Win32Process::new(pi.hProcess, pi.dwProcessId),
            job,
            stdin,
            stdout,
            stderr,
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

    // Keep unused constant check clean if Windows SDK changes error code usage.
    const _: u32 = ERROR_ALREADY_EXISTS;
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
}
