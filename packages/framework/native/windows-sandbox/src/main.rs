mod shared {
    use std::collections::BTreeMap;
    use std::fs;

    #[derive(Debug, PartialEq, Eq)]
    pub struct Config {
        pub profile_name: String,
        pub executable: String,
        pub cwd: String,
        pub online: bool,
        pub args: Vec<String>,
        pub env: BTreeMap<String, String>,
        pub read_roots: Vec<String>,
        pub list_roots: Vec<String>,
        pub writable_roots: Vec<String>,
        pub deny_write_roots: Vec<String>,
        pub listeners: Vec<String>,
    }

    pub fn decode_base64(input: &str) -> Result<String, String> {
        let mut out = Vec::with_capacity(input.len() * 3 / 4);
        let mut buf: u32 = 0;
        let mut bits: u32 = 0;
        for b in input.bytes() {
            let val = match b {
                b'A'..=b'Z' => (b - b'A') as u32,
                b'a'..=b'z' => (b - b'a' + 26) as u32,
                b'0'..=b'9' => (b - b'0' + 52) as u32,
                b'+' => 62,
                b'/' => 63,
                b'=' => break,
                b' ' | b'\t' | b'\r' | b'\n' => continue,
                _ => return Err(format!("Invalid base64 byte: {}", b)),
            };
            buf = (buf << 6) | val;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push(((buf >> bits) & 0xFF) as u8);
            }
        }
        String::from_utf8(out).map_err(|e| format!("Invalid UTF-8 in config: {}", e))
    }

    pub fn parse_config_str(content: &str) -> Result<Config, String> {
        let mut cfg = Config {
            profile_name: String::new(),
            executable: String::new(),
            cwd: String::new(),
            online: false,
            args: Vec::new(),
            env: BTreeMap::new(),
            read_roots: Vec::new(),
            list_roots: Vec::new(),
            writable_roots: Vec::new(),
            deny_write_roots: Vec::new(),
            listeners: Vec::new(),
        };
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, rest)) = line.split_once(' ') else {
                continue;
            };
            match key {
                "PROFILE" => cfg.profile_name = decode_base64(rest)?,
                "EXE" => cfg.executable = decode_base64(rest)?,
                "CWD" => cfg.cwd = decode_base64(rest)?,
                "ONLINE" => cfg.online = rest == "1",
                "ARG" => cfg.args.push(decode_base64(rest)?),
                "READ" => cfg.read_roots.push(decode_base64(rest)?),
                "LIST" => cfg.list_roots.push(decode_base64(rest)?),
                "WRITE" => cfg.writable_roots.push(decode_base64(rest)?),
                "DENY" => cfg.deny_write_roots.push(decode_base64(rest)?),
                "LISTENER" => cfg.listeners.push(decode_base64(rest)?),
                "ENV" => {
                    if let Some((k, v)) = rest.split_once(' ') {
                        cfg.env.insert(decode_base64(k)?, decode_base64(v)?);
                    }
                }
                _ => {}
            }
        }
        Ok(cfg)
    }

    pub fn parse_config(path: &str) -> Result<Config, String> {
        let content = fs::read_to_string(path).map_err(|e| format!("Failed to read config: {}", e))?;
        parse_config_str(&content)
    }

    pub fn quote_arg(arg: &str) -> String {
        if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '\n' | '\x0B' | '"')) {
            return arg.to_string();
        }
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('"');
        let mut backslashes = 0usize;
        for c in arg.chars() {
            if c == '\\' {
                backslashes += 1;
            } else if c == '"' {
                out.extend(std::iter::repeat('\\').take(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            } else {
                out.extend(std::iter::repeat('\\').take(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
        out.extend(std::iter::repeat('\\').take(backslashes * 2));
        out.push('"');
        out
    }

    pub fn env_get_ci(env: &BTreeMap<String, String>, target: &str) -> Option<String> {
        env.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(target))
            .map(|(_, v)| v.clone())
    }

    pub fn json_string(value: &str) -> String {
        let mut out = String::with_capacity(value.len() + 2);
        out.push('"');
        for c in value.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\x08' => out.push_str("\\b"),
                '\x0C' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    pub fn is_strictly_inside_any(candidate: &str, roots: &[String]) -> bool {
        let norm = candidate.trim_end_matches(['\\', '/']).to_ascii_lowercase();
        roots.iter().any(|root| {
            let mut prefix = root.trim_end_matches(['\\', '/']).to_ascii_lowercase();
            prefix.push('\\');
            norm.starts_with(&prefix)
        })
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("cadre-appcontainer is only supported on Windows");
    std::process::exit(2);
}

#[cfg(windows)]
mod win {
    use super::shared::{
        env_get_ci, is_strictly_inside_any, json_string, parse_config, quote_arg,
    };
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, DuplicateHandle, GetLastError, LocalFree, SetHandleInformation,
        DUPLICATE_SAME_ACCESS, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
        WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Networking::WinSock::{
        bind, closesocket, getsockname, listen, socket, WSACleanup, WSAStartup, AF_INET,
        INVALID_SOCKET, IPPROTO_TCP, SOCKADDR, SOCKADDR_IN, SOCKET, SOCKET_ERROR, SOCK_STREAM,
        WSADATA,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW,
        ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
        GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, ACCESS_MODE, DENY_ACCESS,
        EXPLICIT_ACCESS_W, GRANT_ACCESS, REVOKE_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID,
        TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::Isolation::{
        CreateAppContainerProfile, DeleteAppContainerProfile,
        DeriveAppContainerSidFromAppContainerName,
    };
    use windows_sys::Win32::Security::{
        EqualSid, FreeSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
        InitializeSecurityDescriptor, SetKernelObjectSecurity, SetSecurityDescriptorDacl,
        ACCESS_ALLOWED_ACE, ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION,
        AclSizeInformation, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_CAPABILITIES,
        SECURITY_DESCRIPTOR, SE_DACL_PROTECTED, SID_AND_ATTRIBUTES,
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
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateMutexW, CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess,
        GetExitCodeProcess, InitializeProcThreadAttributeList, ReleaseMutex, ResumeThread,
        TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW,
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    };

    const ERROR_ALREADY_EXISTS_HRESULT: i32 = 0x8007_00B7u32 as i32;
    const SDDL_REVISION_1: u32 = 1;
    const SECURITY_DESCRIPTOR_REVISION_1: u32 = 1;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_TRAVERSE: u32 = 0x0020;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const SE_GROUP_ENABLED: u32 = 0x0000_0004;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;
    const INHERIT_ONLY_ACE: u8 = 0x08;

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

    const ACL_MUTEX_NAME: &str = "Local\\cadre-appcontainer-acl-mutex";

    struct AclMutexGuard(HANDLE);

    impl AclMutexGuard {
        unsafe fn acquire() -> Result<Self, String> {
            let name_w = to_wide(ACL_MUTEX_NAME);
            let handle = CreateMutexW(null(), 0, name_w.as_ptr());
            if handle.is_null() {
                return Err(format!("CreateMutexW failed: {}", GetLastError()));
            }
            let wait = WaitForSingleObject(handle, INFINITE);
            if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
                let err = GetLastError();
                CloseHandle(handle);
                return Err(format!("WaitForSingleObject(ACL mutex) failed: {}", err));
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
                    DeleteProcThreadAttributeList(
                        self.attr_list.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST
                    );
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
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn resolve_executable(executable: &str, env: &BTreeMap<String, String>) -> String {
        let p = Path::new(executable);
        if p.is_absolute() {
            return executable.to_string();
        }
        let path_var = env_get_ci(env, "PATH")
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        let pathext_var = env_get_ci(env, "PATHEXT")
            .or_else(|| std::env::var("PATHEXT").ok())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
        let exts: Vec<&str> = pathext_var.split(';').map(str::trim).filter(|s| !s.is_empty()).collect();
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
                let candidate = base.join(format!("{}{}", executable, ext));
                if candidate.is_file() {
                    return candidate.to_string_lossy().into_owned();
                }
            }
            let bare = base.join(executable);
            if bare.is_file() {
                return bare.to_string_lossy().into_owned();
            }
        }
        executable.to_string()
    }

    fn build_env_block(env: &BTreeMap<String, String>) -> Vec<u16> {
        let mut entries: Vec<(&String, &String)> = env.iter().collect();
        entries.sort_by(|(a, _), (b, _)| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()));
        let mut block: Vec<u16> = Vec::new();
        for (k, v) in entries {
            block.extend(OsStr::new(k).encode_wide());
            block.push(b'=' as u16);
            block.extend(OsStr::new(v).encode_wide());
            block.push(0);
        }
        block.push(0);
        block
    }

    fn make_ea(sid: PSID, access_mode: ACCESS_MODE, permissions: u32, inheritance: u32) -> EXPLICIT_ACCESS_W {
        EXPLICIT_ACCESS_W {
            grfAccessPermissions: permissions,
            grfAccessMode: access_mode,
            grfInheritance: inheritance,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: null_mut(),
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: sid as *mut u16,
            },
        }
    }

    unsafe fn read_sddl(sd: PSECURITY_DESCRIPTOR) -> Result<(String, bool), String> {
        let mut control: u16 = 0;
        let mut revision: u32 = 0;
        GetSecurityDescriptorControl(sd, &mut control, &mut revision);
        let was_protected = (control & SE_DACL_PROTECTED) != 0;
        let mut sddl_ptr: *mut u16 = null_mut();
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut sddl_ptr,
            null_mut(),
        );
        if ok == 0 || sddl_ptr.is_null() {
            return Err(format!("ConvertSecurityDescriptorToStringSecurityDescriptorW failed: {}", GetLastError()));
        }
        let mut len = 0usize;
        while *sddl_ptr.add(len) != 0 {
            len += 1;
        }
        let sddl = OsString::from_wide(std::slice::from_raw_parts(sddl_ptr, len))
            .to_string_lossy()
            .into_owned();
        LocalFree(sddl_ptr as *mut _);
        Ok((sddl, was_protected))
    }

    unsafe fn set_dacl_no_propagate(path_w: &[u16], dacl: *mut ACL) -> Result<(), String> {
        let handle = CreateFileW(
            path_w.as_ptr(),
            READ_CONTROL | WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(format!("CreateFileW failed: {}", GetLastError()));
        }
        let mut sd: SECURITY_DESCRIPTOR = zeroed();
        let ok = if InitializeSecurityDescriptor(
            &mut sd as *mut _ as PSECURITY_DESCRIPTOR,
            SECURITY_DESCRIPTOR_REVISION_1,
        ) == 0
        {
            Err(format!("InitializeSecurityDescriptor failed: {}", GetLastError()))
        } else if SetSecurityDescriptorDacl(
            &mut sd as *mut _ as PSECURITY_DESCRIPTOR,
            1,
            dacl,
            0,
        ) == 0
        {
            Err(format!("SetSecurityDescriptorDacl failed: {}", GetLastError()))
        } else if SetKernelObjectSecurity(
            handle,
            DACL_SECURITY_INFORMATION,
            &mut sd as *mut _ as PSECURITY_DESCRIPTOR,
        ) == 0
        {
            Err(format!("SetKernelObjectSecurity failed: {}", GetLastError()))
        } else {
            Ok(())
        };
        CloseHandle(handle);
        ok
    }

    fn minimal_roots(roots: &[String], skip_inside: &[String]) -> Vec<String> {
        let norm = |p: &str| p.trim_end_matches(['\\', '/']).to_ascii_lowercase();
        let mut sorted: Vec<String> = roots
            .iter()
            .filter(|r| !r.is_empty())
            .cloned()
            .collect();
        sorted.sort_by_key(|r| norm(r).len());
        let mut kept: Vec<String> = Vec::new();
        for root in sorted {
            let key = norm(&root);
            let covered_by_skip = skip_inside.iter().any(|s| {
                let sk = norm(s);
                key == sk || key.starts_with(&format!("{}\\", sk))
            });
            if covered_by_skip {
                continue;
            }
            let covered_by_kept = kept.iter().any(|k| {
                let kk = norm(k);
                key == kk || key.starts_with(&format!("{}\\", kk))
            });
            if !covered_by_kept {
                kept.push(root);
            }
        }
        kept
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
        let mut info: ACL_SIZE_INFORMATION = zeroed();
        if GetAclInformation(
            dacl,
            &mut info as *mut _ as *mut _,
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        ) == 0
        {
            return false;
        }
        let inherit_flags = (CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE) as u8;
        let mut self_mask: u32 = 0;
        let mut inherit_mask: u32 = 0;
        for i in 0..info.AceCount {
            let mut ace_ptr: *mut core::ffi::c_void = null_mut();
            if GetAce(dacl, i, &mut ace_ptr) == 0 || ace_ptr.is_null() {
                return false;
            }
            let header = &*(ace_ptr as *const ACE_HEADER);
            if header.AceType == ACCESS_DENIED_ACE_TYPE {
                let ace = &*(ace_ptr as *const ACCESS_DENIED_ACE);
                let ace_sid = &ace.SidStart as *const u32 as PSID;
                if EqualSid(ace_sid, all_app_packages_sid) != 0
                    || EqualSid(ace_sid, app_container_sid) != 0
                {
                    return false;
                }
            } else if header.AceType == ACCESS_ALLOWED_ACE_TYPE {
                let ace = &*(ace_ptr as *const ACCESS_ALLOWED_ACE);
                let ace_sid = &ace.SidStart as *const u32 as PSID;
                if EqualSid(ace_sid, all_app_packages_sid) != 0 {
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

    unsafe fn apply_access(
        path: &str,
        sid: PSID,
        all_app_packages_sid: PSID,
        access_mode: ACCESS_MODE,
        dir_rights: u32,
        file_rights: u32,
        inherit: bool,
        required: bool,
        inside_writable: bool,
        preserve_read: bool,
        touched: &mut Vec<SavedAcl>,
    ) -> Result<(), String> {
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(_) => return Ok(()),
        };
        let is_dir = meta.is_dir();
        let inheritance = if is_dir && inherit {
            CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE
        } else {
            0
        };
        let path_w = to_wide(path);
        let mut saved_sddl: Option<String> = None;
        let mut was_protected = false;

        let res = (|| -> Result<(), String> {
            let mut old_dacl: *mut ACL = null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = null_mut();
            let status = GetNamedSecurityInfoW(
                path_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut old_dacl,
                null_mut(),
                &mut sd,
            );
            if status != 0 {
                return Err(format!("GetNamedSecurityInfoW failed: {}", status));
            }
            if access_mode == GRANT_ACCESS
                && !required
                && dacl_grants_to_all_app_packages(
                    old_dacl,
                    all_app_packages_sid,
                    sid,
                    if is_dir { dir_rights } else { file_rights },
                    is_dir && inherit,
                )
            {
                LocalFree(sd);
                return Ok(());
            }
            if access_mode == DENY_ACCESS && inside_writable {
                let (sddl, prot) = read_sddl(sd)?;
                saved_sddl = Some(sddl);
                was_protected = prot;
                if !prot {
                    let p_status = SetNamedSecurityInfoW(
                        path_w.as_ptr() as *mut u16,
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                        null_mut(),
                        null_mut(),
                        old_dacl,
                        null_mut(),
                    );
                    if p_status != 0 {
                        LocalFree(sd);
                        return Err(format!("SetNamedSecurityInfoW(PROTECTED) failed: {}", p_status));
                    }
                    LocalFree(sd);
                    sd = null_mut();
                    old_dacl = null_mut();
                    let r_status = GetNamedSecurityInfoW(
                        path_w.as_ptr(),
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION,
                        null_mut(),
                        null_mut(),
                        &mut old_dacl,
                        null_mut(),
                        &mut sd,
                    );
                    if r_status != 0 {
                        return Err(format!("GetNamedSecurityInfoW(reload) failed: {}", r_status));
                    }
                }
            }

            let mut entries: Vec<EXPLICIT_ACCESS_W> = Vec::new();
            if access_mode == DENY_ACCESS && inside_writable {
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
            entries.push(make_ea(
                sid,
                access_mode,
                if is_dir { dir_rights } else { file_rights },
                inheritance,
            ));

            let mut new_dacl: *mut ACL = null_mut();
            let acl_status = SetEntriesInAclW(
                entries.len() as u32,
                entries.as_ptr(),
                old_dacl,
                &mut new_dacl,
            );
            LocalFree(sd);
            if acl_status != 0 {
                return Err(format!("SetEntriesInAclW failed: {}", acl_status));
            }
            let set_status = if !inherit && is_dir {
                set_dacl_no_propagate(&path_w, new_dacl)
            } else {
                let set_flags = if access_mode == DENY_ACCESS && inside_writable {
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION
                } else {
                    DACL_SECURITY_INFORMATION
                };
                let st = SetNamedSecurityInfoW(
                    path_w.as_ptr() as *mut u16,
                    SE_FILE_OBJECT,
                    set_flags,
                    null_mut(),
                    null_mut(),
                    new_dacl,
                    null_mut(),
                );
                if st == 0 {
                    Ok(())
                } else {
                    Err(format!("SetNamedSecurityInfoW failed: {}", st))
                }
            };
            LocalFree(new_dacl as *mut _);
            set_status?;
            touched.push(SavedAcl {
                path: path.to_string(),
                sddl: saved_sddl,
                was_protected,
                no_propagate: !inherit && is_dir,
            });
            Ok(())
        })();

        match res {
            Ok(()) => Ok(()),
            Err(e) if required => Err(format!("Failed to apply ACL on {}: {}", path, e)),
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
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            ) != 0
            {
                let mut dacl: *mut ACL = null_mut();
                let mut status_ok = false;
                let mut sd_dacl_present = 0i32;
                let mut sd_dacl_defaulted = 0i32;
                if windows_sys::Win32::Security::GetSecurityDescriptorDacl(
                    sd,
                    &mut sd_dacl_present,
                    &mut dacl,
                    &mut sd_dacl_defaulted,
                ) != 0
                {
                    status_ok = sd_dacl_present != 0;
                }
                if status_ok {
                    let flags = DACL_SECURITY_INFORMATION
                        | if saved.was_protected {
                            PROTECTED_DACL_SECURITY_INFORMATION
                        } else {
                            UNPROTECTED_DACL_SECURITY_INFORMATION
                        };
                    SetNamedSecurityInfoW(
                        path_w.as_ptr() as *mut u16,
                        SE_FILE_OBJECT,
                        flags,
                        null_mut(),
                        null_mut(),
                        dacl,
                        null_mut(),
                    );
                }
                LocalFree(sd);
            }
            return;
        }

        let mut old_dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        if GetNamedSecurityInfoW(
            path_w.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut old_dacl,
            null_mut(),
            &mut sd,
        ) != 0
        {
            return;
        }
        let entry = make_ea(sid, REVOKE_ACCESS, 0, 0);
        let mut new_dacl: *mut ACL = null_mut();
        if SetEntriesInAclW(1, &entry, old_dacl, &mut new_dacl) == 0 {
            if saved.no_propagate {
                let _ = set_dacl_no_propagate(&path_w, new_dacl);
            } else {
                SetNamedSecurityInfoW(
                    path_w.as_ptr() as *mut u16,
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    new_dacl,
                    null_mut(),
                );
            }
            LocalFree(new_dacl as *mut _);
        }
        LocalFree(sd);
    }

    unsafe fn duplicate_inheritable(handle: HANDLE) -> HANDLE {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return null_mut();
        }
        let current = GetCurrentProcess();
        let mut dup: HANDLE = null_mut();
        if DuplicateHandle(
            current,
            handle,
            current,
            &mut dup,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        ) == 0
        {
            return null_mut();
        }
        dup
    }

    pub fn run(config_path: &str) -> Result<i32, String> {
        let mut cfg = parse_config(config_path)?;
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
                return Err(format!("CreateAppContainerProfile failed: 0x{:08X}", hr as u32));
            }

            let traverse_rights = FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE;
            let list_rights = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE;
            let read_rights = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | SYNCHRONIZE;
            let write_rights =
                FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE | SYNCHRONIZE;
            let deny_file_rights = FILE_GENERIC_WRITE | DELETE | WRITE_DAC | WRITE_OWNER;
            let deny_dir_rights = deny_file_rights | FILE_DELETE_CHILD;

            let mut ancestors: Vec<String> = Vec::new();
            let mut seen_ancestors = std::collections::BTreeSet::new();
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
                        .any(|d| d.to_ascii_lowercase() == key)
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
                    GRANT_ACCESS,
                    traverse_rights,
                    traverse_rights,
                    false,
                    false,
                    false,
                    false,
                    &mut guard.touched,
                )?;
            }

            for root in &minimal_read {
                apply_access(
                    root,
                    guard.app_container_sid,
                    guard.all_app_packages_sid,
                    GRANT_ACCESS,
                    read_rights,
                    read_rights,
                    true,
                    false,
                    false,
                    false,
                    &mut guard.touched,
                )?;
            }
            for root in &cfg.list_roots {
                apply_access(
                    root,
                    guard.app_container_sid,
                    guard.all_app_packages_sid,
                    GRANT_ACCESS,
                    list_rights,
                    list_rights,
                    false,
                    false,
                    false,
                    false,
                    &mut guard.touched,
                )?;
            }
            for root in &minimal_writable {
                apply_access(
                    root,
                    guard.app_container_sid,
                    guard.all_app_packages_sid,
                    GRANT_ACCESS,
                    write_rights,
                    write_rights,
                    true,
                    true,
                    false,
                    false,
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
                    DENY_ACCESS,
                    deny_dir_rights,
                    deny_file_rights,
                    true,
                    true,
                    inside_writable,
                    preserve_read,
                    &mut guard.touched,
                )?;
            }
            drop(acl_lock);

            if !cfg.listeners.is_empty() {
                let mut wsa: WSADATA = zeroed();
                if WSAStartup(0x0202, &mut wsa) != 0 {
                    return Err("WSAStartup failed".to_string());
                }
                guard.wsa_started = true;
                let mut ports_json = String::from("{");
                let mut handles_json = String::from("{");
                for (i, name) in cfg.listeners.iter().enumerate() {
                    let sock = socket(AF_INET as i32, SOCK_STREAM, IPPROTO_TCP);
                    if sock == INVALID_SOCKET {
                        return Err("socket() failed".to_string());
                    }
                    guard.sockets.push(sock);
                    let mut addr: SOCKADDR_IN = zeroed();
                    addr.sin_family = AF_INET;
                    addr.sin_addr.S_un.S_addr = u32::from_ne_bytes([127, 0, 0, 1]);
                    addr.sin_port = 0;
                    if bind(
                        sock,
                        &addr as *const SOCKADDR_IN as *const SOCKADDR,
                        size_of::<SOCKADDR_IN>() as i32,
                    ) == SOCKET_ERROR
                    {
                        return Err("bind() failed".to_string());
                    }
                    if listen(sock, 128) == SOCKET_ERROR {
                        return Err("listen() failed".to_string());
                    }
                    let mut bound: SOCKADDR_IN = zeroed();
                    let mut bound_len = size_of::<SOCKADDR_IN>() as i32;
                    if getsockname(
                        sock,
                        &mut bound as *mut SOCKADDR_IN as *mut SOCKADDR,
                        &mut bound_len,
                    ) == SOCKET_ERROR
                    {
                        return Err("getsockname() failed".to_string());
                    }
                    SetHandleInformation(sock as HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                    let port = u16::from_be(bound.sin_port);
                    if i > 0 {
                        ports_json.push(',');
                        handles_json.push(',');
                    }
                    ports_json.push_str(&format!("{}:{}", json_string(name), port));
                    handles_json.push_str(&format!("{}:{}", json_string(name), sock));
                }
                ports_json.push('}');
                handles_json.push('}');
                cfg.env
                    .insert("LISTEN_FDS".to_string(), cfg.listeners.len().to_string());
                cfg.env
                    .insert("LISTEN_FDNAMES".to_string(), cfg.listeners.join(":"));
                cfg.env
                    .insert("CADRE_LOOPBACK_PORTS".to_string(), ports_json);
                cfg.env
                    .insert("CADRE_LOOPBACK_HANDLES".to_string(), handles_json);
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
                &job_info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                return Err(format!("SetInformationJobObject failed: {}", GetLastError()));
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
                sec_cap.Capabilities = &mut cap_attr;
                sec_cap.CapabilityCount = 1;
            }

            let dup_in = duplicate_inheritable(GetStdHandle(STD_INPUT_HANDLE));
            let dup_out = duplicate_inheritable(GetStdHandle(STD_OUTPUT_HANDLE));
            let dup_err = duplicate_inheritable(GetStdHandle(STD_ERROR_HANDLE));
            if !dup_in.is_null() {
                guard.handles.push(dup_in);
            }
            if !dup_out.is_null() {
                guard.handles.push(dup_out);
            }
            if !dup_err.is_null() {
                guard.handles.push(dup_err);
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
            let attr_list_ptr = guard.attr_list.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
            if InitializeProcThreadAttributeList(attr_list_ptr, attr_count, 0, &mut attr_size) == 0 {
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
                &mut sec_cap as *mut _ as *mut _,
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
                    inherit_handles.as_mut_ptr() as *mut _,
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
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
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
                    .unwrap_or_else(|| "C:\\Windows\\System32\\cmd.exe".to_string());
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
            si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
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
                if inherit_handles.is_empty() { 0 } else { 1 },
                flags,
                env_block.as_ptr() as *const _,
                cwd_w.as_ptr(),
                &si.StartupInfo,
                &mut pi,
            ) == 0
            {
                return Err(format!(
                    "CreateProcessW failed for {}: {}",
                    resolved_exe,
                    GetLastError()
                ));
            }

            guard.handles.push(pi.hThread);
            guard.handles.push(pi.hProcess);

            if AssignProcessToJobObject(job, pi.hProcess) == 0 {
                let err = GetLastError();
                TerminateProcess(pi.hProcess, 1);
                return Err(format!("AssignProcessToJobObject failed: {}", err));
            }
            if ResumeThread(pi.hThread) == u32::MAX {
                let err = GetLastError();
                TerminateProcess(pi.hProcess, 1);
                return Err(format!("ResumeThread failed: {}", err));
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
            Ok(exit_code as i32)
        }
    }
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 2 {
        eprintln!("Usage: cadre-appcontainer <config-file>");
        std::process::exit(2);
    }
    match win::run(&args[1]) {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("{}", err);
            std::process::exit(125);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shared::{
        decode_base64, env_get_ci, is_strictly_inside_any, json_string, parse_config,
        parse_config_str, quote_arg,
    };
    use std::collections::BTreeMap;

    fn b64(s: &str) -> String {
        const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = s.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(n & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    #[test]
    fn decode_base64_handles_ascii_utf8_whitespace_and_errors() {
        assert_eq!(decode_base64(&b64("")).unwrap(), "");
        assert_eq!(decode_base64(&b64("hello world")).unwrap(), "hello world");
        assert_eq!(decode_base64(&b64("C:\\Program Files\\Node 🚀")).unwrap(), "C:\\Program Files\\Node 🚀");
        assert_eq!(decode_base64(" aGVs bG8= \n").unwrap(), "hello");
        assert!(decode_base64("abc$def").unwrap_err().contains("Invalid base64 byte"));
        // 0xFF 0xFE is not valid UTF-8
        assert!(decode_base64("//4=").unwrap_err().contains("Invalid UTF-8"));
    }

    #[test]
    fn parse_config_str_parses_all_directives_and_rejects_bad_base64() {
        let raw = format!(
            "\nPROFILE {}\nEXE {}\nCWD {}\nONLINE 1\nARG {}\nARG {}\nENV {} {}\nREAD {}\nLIST {}\nWRITE {}\nDENY {}\nLISTENER {}\nUNKNOWN ignored\nNO_SPACE_LINE\n",
            b64("cadre.sandbox.1"),
            b64("C:\\node.exe"),
            b64("C:\\work"),
            b64("-e"),
            b64("console.log('hi')"),
            b64("FOO"),
            b64("bar=baz"),
            b64("C:\\read"),
            b64("C:\\list"),
            b64("C:\\work"),
            b64("C:\\work\\.git"),
            b64("rpc"),
        );
        let cfg = parse_config_str(&raw).unwrap();
        assert_eq!(cfg.profile_name, "cadre.sandbox.1");
        assert_eq!(cfg.executable, "C:\\node.exe");
        assert_eq!(cfg.cwd, "C:\\work");
        assert!(cfg.online);
        assert_eq!(cfg.args, vec!["-e", "console.log('hi')"]);
        assert_eq!(cfg.env.get("FOO").map(String::as_str), Some("bar=baz"));
        assert_eq!(cfg.read_roots, vec!["C:\\read"]);
        assert_eq!(cfg.list_roots, vec!["C:\\list"]);
        assert_eq!(cfg.writable_roots, vec!["C:\\work"]);
        assert_eq!(cfg.deny_write_roots, vec!["C:\\work\\.git"]);
        assert_eq!(cfg.listeners, vec!["rpc"]);

        assert!(parse_config_str("PROFILE @@@").is_err());
        assert!(parse_config("/nonexistent/cadre-test-config.cfg").is_err());
    }

    #[test]
    fn quote_arg_follows_windows_createprocess_escaping_rules() {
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
        env.insert("Path".to_string(), "C:\\Windows".to_string());
        assert_eq!(env_get_ci(&env, "PATH").as_deref(), Some("C:\\Windows"));
        assert_eq!(env_get_ci(&env, "path").as_deref(), Some("C:\\Windows"));
        assert_eq!(env_get_ci(&env, "MISSING"), None);
    }

    #[test]
    fn json_string_escapes_quotes_backslashes_and_control_chars() {
        assert_eq!(json_string("abc"), "\"abc\"");
        assert_eq!(json_string("a\"b\\c\n\r\t\x08\x0C\x01"), "\"a\\\"b\\\\c\\n\\r\\t\\b\\f\\u0001\"");
    }

    #[test]
    fn is_strictly_inside_any_enforces_path_boundaries_case_insensitively() {
        let roots = vec!["C:\\Work\\Tree\\".to_string(), "D:\\Data".to_string()];
        assert!(is_strictly_inside_any("c:\\work\\tree\\.git", &roots));
        assert!(is_strictly_inside_any("C:\\Work\\Tree\\sub\\file.txt", &roots));
        // Exact match is NOT strictly inside
        assert!(!is_strictly_inside_any("C:\\Work\\Tree", &roots));
        // Sibling with shared prefix must NOT match
        assert!(!is_strictly_inside_any("C:\\Work\\Tree2\\file.txt", &roots));
        assert!(!is_strictly_inside_any("E:\\Other", &roots));
    }
}
