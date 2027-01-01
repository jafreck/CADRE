//! Windows `AppContainer` + Job Object confinement driver.
//!
//! Streams the launch configuration to `cadre-helper.exe appcontainer` as a
//! length-prefixed binary frame over an inherited anonymous pipe (never temp files).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use uuid::Uuid;

use crate::drivers::{BoxFuture, PreparedSpawn, SandboxDriver};
use crate::error::SandboxError;
#[cfg(windows)]
use crate::process::ProcessSpawnRequest;
use crate::process::{ConfinedChild, unwrap_windows_cmd_wrapper};
use crate::types::{SandboxCapabilities, SandboxMechanism, ShellMode};

/// Environment variable set inside Windows `AppContainer` processes for loopback socket handles.
pub const WINDOWS_LOOPBACK_HANDLES_ENV: &str = "CADRE_LOOPBACK_HANDLES";

/// Environment variable set inside Windows `AppContainer` processes for loopback ports.
pub const WINDOWS_LOOPBACK_PORTS_ENV: &str = "CADRE_LOOPBACK_PORTS";

/// 4-byte wire magic header matching `cadre-helper::protocol::WIRE_MAGIC`.
pub const WIRE_MAGIC: [u8; 4] = *b"CAC1";

/// Supported binary payload version matching `cadre-helper::protocol::PROTOCOL_VERSION`.
pub const PROTOCOL_VERSION: u8 = 1;

/// Maximum binary payload size (16 MiB).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum collection item count.
pub const MAX_COLLECTION_ITEMS: usize = 65_536;

/// Wire configuration transferred over an inherited pipe to `cadre-helper appcontainer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppContainerWireConfig {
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

fn push_u32(out: &mut Vec<u8>, value: usize) -> Result<(), SandboxError> {
    let v = u32::try_from(value).map_err(|_| {
        SandboxError::ProcessFailed("AppContainer frame length exceeds u32::MAX".to_owned())
    })?;
    out.extend_from_slice(&v.to_le_bytes());
    Ok(())
}

fn push_str(out: &mut Vec<u8>, value: &str) -> Result<(), SandboxError> {
    push_u32(out, value.len())?;
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn push_str_list(out: &mut Vec<u8>, values: &[String]) -> Result<(), SandboxError> {
    if values.len() > MAX_COLLECTION_ITEMS {
        return Err(SandboxError::PolicyDenied(format!(
            "AppContainer list count {} exceeds limit {MAX_COLLECTION_ITEMS}",
            values.len()
        )));
    }
    push_u32(out, values.len())?;
    for item in values {
        push_str(out, item)?;
    }
    Ok(())
}

/// Encode an [`AppContainerWireConfig`] into the exact binary wire frame expected
/// by `cadre-helper appcontainer`.
pub fn encode_appcontainer_frame(config: &AppContainerWireConfig) -> Result<Vec<u8>, SandboxError> {
    let mut payload = Vec::with_capacity(512);
    payload.push(PROTOCOL_VERSION);
    payload.push(u8::from(config.online));
    push_str(&mut payload, &config.profile_name)?;
    push_str(&mut payload, &config.executable)?;
    push_str(&mut payload, &config.cwd)?;
    push_str_list(&mut payload, &config.args)?;

    if config.env.len() > MAX_COLLECTION_ITEMS {
        return Err(SandboxError::PolicyDenied(format!(
            "AppContainer env count {} exceeds limit {MAX_COLLECTION_ITEMS}",
            config.env.len()
        )));
    }
    push_u32(&mut payload, config.env.len())?;
    for (k, v) in &config.env {
        push_str(&mut payload, k)?;
        push_str(&mut payload, v)?;
    }

    push_str_list(&mut payload, &config.read_roots)?;
    push_str_list(&mut payload, &config.list_roots)?;
    push_str_list(&mut payload, &config.writable_roots)?;
    push_str_list(&mut payload, &config.deny_write_roots)?;
    push_str_list(&mut payload, &config.listeners)?;

    if payload.len() > MAX_FRAME_BYTES {
        return Err(SandboxError::PolicyDenied(format!(
            "AppContainer frame size {} exceeds maximum {MAX_FRAME_BYTES}",
            payload.len()
        )));
    }

    let mut frame = Vec::with_capacity(8 + payload.len());
    frame.extend_from_slice(&WIRE_MAGIC);
    push_u32(&mut frame, payload.len())?;
    frame.extend_from_slice(&payload);
    Ok(frame)
}

struct FrameReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> FrameReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_u8(&mut self) -> Result<u8, SandboxError> {
        let b = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| SandboxError::ProcessFailed("unexpected EOF".to_owned()))?;
        self.pos += 1;
        Ok(b)
    }

    fn read_u32(&mut self) -> Result<usize, SandboxError> {
        let end = self
            .pos
            .checked_add(4)
            .ok_or_else(|| SandboxError::ProcessFailed("unexpected EOF".to_owned()))?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| SandboxError::ProcessFailed("unexpected EOF".to_owned()))?;
        self.pos = end;
        usize::try_from(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
            .map_err(|_| SandboxError::ProcessFailed("length overflow".to_owned()))
    }

    fn read_str(&mut self) -> Result<String, SandboxError> {
        let len = self.read_u32()?;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| SandboxError::ProcessFailed("unexpected EOF".to_owned()))?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| SandboxError::ProcessFailed("unexpected EOF".to_owned()))?;
        self.pos = end;
        String::from_utf8(slice.to_vec())
            .map_err(|err| SandboxError::ProcessFailed(format!("invalid UTF-8: {err}")))
    }

    fn read_list(&mut self) -> Result<Vec<String>, SandboxError> {
        let count = self.read_u32()?;
        if count > MAX_COLLECTION_ITEMS {
            return Err(SandboxError::ProcessFailed(
                "collection exceeds maximum size".to_owned(),
            ));
        }
        let mut out = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            out.push(self.read_str()?);
        }
        Ok(out)
    }
}

/// Decode a binary frame produced by [`encode_appcontainer_frame`] (used in cross-OS tests).
pub fn decode_appcontainer_frame(frame: &[u8]) -> Result<AppContainerWireConfig, SandboxError> {
    if frame.len() < 8 {
        return Err(SandboxError::ProcessFailed(
            "AppContainer frame truncated before header".to_owned(),
        ));
    }
    if frame[..4] != WIRE_MAGIC {
        return Err(SandboxError::ProcessFailed(
            "AppContainer frame has invalid magic".to_owned(),
        ));
    }
    let payload_len = usize::try_from(u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]))
        .map_err(|_| {
            SandboxError::ProcessFailed("AppContainer frame length overflow".to_owned())
        })?;
    if payload_len > MAX_FRAME_BYTES || frame.len() != 8 + payload_len {
        return Err(SandboxError::ProcessFailed(
            "AppContainer frame length mismatch".to_owned(),
        ));
    }

    let mut reader = FrameReader::new(&frame[8..]);
    let version = reader.read_u8()?;
    if version != PROTOCOL_VERSION {
        return Err(SandboxError::ProcessFailed(format!(
            "unsupported protocol version {version}"
        )));
    }
    let online = match reader.read_u8()? {
        0 => false,
        1 => true,
        other => {
            return Err(SandboxError::ProcessFailed(format!(
                "invalid bool byte {other}"
            )));
        }
    };
    let profile_name = reader.read_str()?;
    let executable = reader.read_str()?;
    let cwd = reader.read_str()?;
    let args = reader.read_list()?;
    let env_count = reader.read_u32()?;
    if env_count > MAX_COLLECTION_ITEMS {
        return Err(SandboxError::ProcessFailed(
            "env count exceeds maximum size".to_owned(),
        ));
    }
    let mut env = BTreeMap::new();
    for _ in 0..env_count {
        let k = reader.read_str()?;
        let v = reader.read_str()?;
        env.insert(k, v);
    }
    let read_roots = reader.read_list()?;
    let list_roots = reader.read_list()?;
    let writable_roots = reader.read_list()?;
    let deny_write_roots = reader.read_list()?;
    let listeners = reader.read_list()?;

    if reader.pos != reader.buf.len() {
        return Err(SandboxError::ProcessFailed(
            "trailing bytes in AppContainer frame".to_owned(),
        ));
    }

    Ok(AppContainerWireConfig {
        profile_name,
        executable,
        cwd,
        online,
        args,
        env,
        read_roots,
        list_roots,
        writable_roots,
        deny_write_roots,
        listeners,
    })
}

/// Protected Windows system directories whose ACLs must never be mutated by CADRE.
pub fn windows_protected_system_roots(env: &BTreeMap<String, String>) -> Vec<String> {
    let get = |key: &str| {
        env.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    };
    let candidates = [
        get("SystemRoot")
            .or_else(|| get("WINDIR"))
            .unwrap_or("C:\\Windows"),
        get("ProgramFiles").unwrap_or("C:\\Program Files"),
        get("ProgramFiles(x86)").unwrap_or("C:\\Program Files (x86)"),
        get("CommonProgramFiles").unwrap_or("C:\\Program Files\\Common Files"),
        get("CommonProgramFiles(x86)").unwrap_or("C:\\Program Files (x86)\\Common Files"),
        get("ProgramData").unwrap_or("C:\\ProgramData"),
    ];
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for cand in candidates {
        let trimmed = cand.trim_end_matches(['/', '\\']).to_owned();
        if !trimmed.is_empty() && seen.insert(trimmed.clone()) {
            out.push(trimmed);
        }
    }
    out
}

/// Returns true iff `target_path` equals or lies inside a protected Windows system root.
pub fn is_windows_system_root(target_path: &str, env: &BTreeMap<String, String>) -> bool {
    let target_slashes = target_path.replace('/', "\\");
    let stripped_target = crate::policy::strip_verbatim_prefix_str(&target_slashes);
    let lower = stripped_target
        .to_ascii_lowercase()
        .trim_end_matches('\\')
        .to_owned();
    for root in windows_protected_system_roots(env) {
        let root_slashes = root.replace('/', "\\");
        let stripped_root = crate::policy::strip_verbatim_prefix_str(&root_slashes);
        let norm_root = stripped_root
            .to_ascii_lowercase()
            .trim_end_matches('\\')
            .to_owned();
        if lower == norm_root || lower.starts_with(&format!("{norm_root}\\")) {
            return true;
        }
    }
    false
}

/// Build an [`AppContainerWireConfig`] from a validated [`PreparedSpawn`].
pub fn build_appcontainer_config(
    prepared: &PreparedSpawn,
    host_env: &BTreeMap<String, String>,
) -> AppContainerWireConfig {
    let writable_roots: Vec<String> = prepared
        .fs
        .writable_dirs
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let writable_lower: BTreeSet<String> = writable_roots
        .iter()
        .map(|p| p.to_ascii_lowercase())
        .collect();

    let read_roots: Vec<String> = prepared
        .fs
        .read_roots
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| {
            !is_windows_system_root(p, host_env)
                && !writable_lower.contains(&p.to_ascii_lowercase())
        })
        .collect();

    let mut deny_seen = BTreeSet::new();
    let deny_write_roots: Vec<String> = prepared
        .fs
        .strict_deny_write_roots
        .iter()
        .chain(prepared.fs.read_only_paths.iter())
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !is_windows_system_root(p, host_env) && deny_seen.insert(p.clone()))
        .collect();

    let (executable, args) = if matches!(prepared.request.shell, ShellMode::None)
        && Path::new(&prepared.target_command)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
    {
        unwrap_windows_cmd_wrapper(Path::new(&prepared.target_command), &prepared.target_args)
            .unwrap_or_else(|| {
                (
                    prepared.target_command.clone(),
                    prepared.target_args.clone(),
                )
            })
    } else {
        (
            prepared.target_command.clone(),
            prepared.target_args.clone(),
        )
    };

    AppContainerWireConfig {
        profile_name: format!("cadre.sandbox.{}", Uuid::new_v4().simple()),
        executable,
        cwd: prepared.cwd.to_string_lossy().into_owned(),
        online: prepared.request.network.is_online(),
        args,
        env: prepared.env.clone(),
        read_roots,
        list_roots: Vec::new(),
        writable_roots,
        deny_write_roots,
        listeners: prepared.listeners.iter().map(|l| l.name.clone()).collect(),
    }
}

/// Windows `AppContainer` + Job Object confinement driver.
#[derive(Debug, Default, Clone, Copy)]
pub struct AppContainerDriver;

impl AppContainerDriver {
    /// Create a new [`AppContainerDriver`].
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(windows)]
mod win_pipe {
    use std::fs::File;
    use std::io::Write;
    use std::mem::size_of;
    use std::os::windows::io::FromRawHandle;
    use std::ptr::null_mut;
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::CreatePipe;

    use crate::error::SandboxError;

    /// Serializes creation of inheritable config pipe handles across `ConfinedChild::spawn`
    /// and immediate parent close so concurrent AppContainer spawns cannot inherit each
    /// other's config pipe read handles.
    pub static CONFIG_PIPE_SPAWN_LOCK: Mutex<()> = Mutex::new(());

    pub struct InheritedConfigPipe {
        pub read_handle: HANDLE,
        write_file: Option<File>,
    }

    impl InheritedConfigPipe {
        pub fn create() -> Result<Self, SandboxError> {
            let sa = SECURITY_ATTRIBUTES {
                nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
                lpSecurityDescriptor: null_mut(),
                bInheritHandle: 1,
            };
            let mut read_handle: HANDLE = null_mut();
            let mut write_handle: HANDLE = null_mut();
            // SAFETY: Creates an anonymous pipe with an inheritable read end and non-inheritable write end.
            unsafe {
                if CreatePipe(&mut read_handle, &mut write_handle, &sa, 0) == 0 {
                    return Err(SandboxError::ProcessFailed(format!(
                        "CreatePipe failed: {}",
                        GetLastError()
                    )));
                }
                if SetHandleInformation(write_handle, HANDLE_FLAG_INHERIT, 0) == 0 {
                    let err = GetLastError();
                    CloseHandle(read_handle);
                    CloseHandle(write_handle);
                    return Err(SandboxError::ProcessFailed(format!(
                        "SetHandleInformation failed: {err}"
                    )));
                }
                let write_file = File::from_raw_handle(write_handle);
                Ok(Self {
                    read_handle,
                    write_file: Some(write_file),
                })
            }
        }

        pub fn read_handle_u64(&self) -> u64 {
            self.read_handle as usize as u64
        }

        pub fn close_read_handle(&mut self) {
            // SAFETY: Parent closes its copy of the inherited read handle right after spawn.
            unsafe {
                if !self.read_handle.is_null() {
                    CloseHandle(self.read_handle);
                    self.read_handle = null_mut();
                }
            }
        }

        pub fn spawn_frame_writer(mut self, frame: Vec<u8>) {
            self.close_read_handle();
            if let Some(mut file) = self.write_file.take() {
                std::thread::spawn(move || {
                    let _ = file.write_all(&frame);
                    let _ = file.flush();
                });
            }
        }
    }

    impl Drop for InheritedConfigPipe {
        fn drop(&mut self) {
            self.close_read_handle();
        }
    }
}

#[cfg(windows)]
fn spawn_appcontainer_windows(prepared: PreparedSpawn) -> Result<ConfinedChild, SandboxError> {
    let helper = prepared.helper_path.as_ref().ok_or_else(|| {
        SandboxError::HelperMissing(
            "cadre-helper.exe is required for Windows AppContainer confinement".to_owned(),
        )
    })?;
    let host_env: BTreeMap<String, String> = std::env::vars().collect();
    let cfg = build_appcontainer_config(&prepared, &host_env);
    let frame = encode_appcontainer_frame(&cfg)?;

    let (child, pipe) = {
        let _spawn_guard = win_pipe::CONFIG_PIPE_SPAWN_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut pipe = win_pipe::InheritedConfigPipe::create()?;
        let handle_arg = pipe.read_handle_u64().to_string();

        let child = ConfinedChild::spawn(ProcessSpawnRequest {
            command: helper.to_string_lossy().into_owned(),
            args: vec![
                "appcontainer".to_owned(),
                "--config-handle".to_owned(),
                handle_arg,
            ],
            cwd: prepared.cwd,
            env: prepared.env,
            timeout: prepared.request.timeout,
            kill_grace: prepared.request.kill_grace,
            process_group: prepared.process_group,
        })?;
        pipe.close_read_handle();
        (child, pipe)
    };

    pipe.spawn_frame_writer(frame);
    Ok(child)
}

impl SandboxDriver for AppContainerDriver {
    fn mechanism(&self) -> SandboxMechanism {
        SandboxMechanism::AppContainer
    }

    fn confined(&self) -> bool {
        true
    }

    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities {
            loopback: false,
            forward_host_ports: false,
            loopback_listeners: true,
        }
    }

    fn check_available(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
        Box::pin(async {
            if !cfg!(windows) {
                return Err(SandboxError::DriverUnavailable(format!(
                    "AppContainer confinement is only available on Windows (current OS: {})",
                    std::env::consts::OS
                )));
            }
            Ok(())
        })
    }

    fn spawn(&self, prepared: PreparedSpawn) -> BoxFuture<'_, Result<ConfinedChild, SandboxError>> {
        Box::pin(async move {
            if prepared.request.network.is_loopback() {
                return Err(SandboxError::DriverUnavailable(
                    "AppContainer confinement does not support isolated loopback network mode"
                        .to_owned(),
                ));
            }
            #[cfg(not(windows))]
            {
                let _ = prepared;
                Err(SandboxError::DriverUnavailable(format!(
                    "AppContainer confinement is only available on Windows (current OS: {})",
                    std::env::consts::OS
                )))
            }
            #[cfg(windows)]
            {
                spawn_appcontainer_windows(prepared)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn golden_windows_protected_system_roots_match_v025() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("fixtures")
            .join("golden")
            .join("sandbox")
            .join("appcontainer-configs.json");
        let raw = std::fs::read_to_string(&fixture_path)
            .expect("fixtures/golden/sandbox/appcontainer-configs.json should exist");
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();

        let env_obj = doc["protectedSystemRoots"]["env"].as_object().unwrap();
        let env: BTreeMap<String, String> = env_obj
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect();
        let expected_roots: Vec<String> = doc["protectedSystemRoots"]["roots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(windows_protected_system_roots(&env), expected_roots);

        for check in doc["protectedSystemRoots"]["checks"].as_array().unwrap() {
            let path = check["path"].as_str().unwrap();
            let expected = check["isSystemRoot"].as_bool().unwrap();
            assert_eq!(
                is_windows_system_root(path, &env),
                expected,
                "system root check mismatch for {path}"
            );
        }
    }

    #[test]
    fn appcontainer_binary_frame_roundtrips_all_golden_configs() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("fixtures")
            .join("golden")
            .join("sandbox")
            .join("appcontainer-configs.json");
        let raw = std::fs::read_to_string(&fixture_path).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();

        let str_list = |v: &serde_json::Value| -> Vec<String> {
            v.as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };

        for case in doc["cases"].as_array().unwrap() {
            let inp = &case["input"];
            let env: BTreeMap<String, String> = inp["env"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect();
            let listeners: Vec<String> = inp["loopbackListeners"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["name"].as_str().unwrap().to_owned())
                .collect();
            let cfg = AppContainerWireConfig {
                profile_name: inp["profileName"].as_str().unwrap().to_owned(),
                executable: inp["executable"].as_str().unwrap().to_owned(),
                cwd: inp["cwd"].as_str().unwrap().to_owned(),
                online: inp["online"].as_bool().unwrap(),
                args: str_list(&inp["args"]),
                env,
                read_roots: str_list(&inp["readRoots"]),
                list_roots: str_list(&inp["listRoots"]),
                writable_roots: str_list(&inp["writableRoots"]),
                deny_write_roots: str_list(&inp["denyWriteRoots"]),
                listeners,
            };
            let frame = encode_appcontainer_frame(&cfg).unwrap();
            assert_eq!(&frame[..4], &WIRE_MAGIC);
            let decoded = decode_appcontainer_frame(&frame).unwrap();
            assert_eq!(decoded, cfg);
        }
    }

    #[test]
    fn is_windows_system_root_strips_verbatim_and_unc_prefixes() {
        let env = BTreeMap::from([
            ("SystemRoot".to_owned(), r"C:\Windows".to_owned()),
            ("ProgramFiles".to_owned(), r"C:\Program Files".to_owned()),
            (
                "ProgramData".to_owned(),
                r"\\server\share\ProgramData".to_owned(),
            ),
        ]);

        assert!(is_windows_system_root(r"\\?\C:\Windows\System32", &env));
        assert!(is_windows_system_root(r"\\?\C:\Windows", &env));
        assert!(is_windows_system_root(r"//?/C:/Windows/System32", &env));
        assert!(is_windows_system_root(r"\\?\C:\Program Files\Tool", &env));
        assert!(is_windows_system_root(
            r"\\?\UNC\server\share\ProgramData\sub",
            &env
        ));
        assert!(is_windows_system_root(
            r"\\?\unc\server\share\ProgramData",
            &env
        ));
        assert!(!is_windows_system_root(
            r"\\?\UNC\server\share\workspace",
            &env
        ));
        assert!(!is_windows_system_root(r"\\?\C:\Users\dev\repo", &env));
    }

    #[test]
    fn build_appcontainer_config_filters_verbatim_system_roots() {
        use crate::policy::ResolvedFsPolicy;
        use crate::types::SpawnRequest;

        let host_env = BTreeMap::from([
            ("SystemRoot".to_owned(), r"C:\Windows".to_owned()),
            ("ProgramFiles".to_owned(), r"C:\Program Files".to_owned()),
        ]);
        let prepared = PreparedSpawn {
            request: SpawnRequest::new("cmd.exe", r"C:\work"),
            cwd: PathBuf::from(r"C:\work"),
            target_command: "cmd.exe".to_owned(),
            target_args: Vec::new(),
            fs: ResolvedFsPolicy {
                read_roots: vec![
                    PathBuf::from(r"\\?\C:\Windows\System32"),
                    PathBuf::from(r"\\?\C:\Program Files\Tool"),
                    PathBuf::from(r"C:\tools\bin"),
                ],
                explicit_read_roots: Vec::new(),
                writable_dirs: vec![PathBuf::from(r"C:\work")],
                requested_writable: vec![PathBuf::from(r"C:\work")],
                read_only_paths: Vec::new(),
                strict_deny_write_roots: vec![
                    PathBuf::from(r"\\?\C:\Windows\System32\drivers"),
                    PathBuf::from(r"C:\work\.git"),
                ],
                default_deny_parent_roots: Vec::new(),
            },
            env: BTreeMap::new(),
            extra_path: Vec::new(),
            invocation_dir: None,
            scratch_dir: None,
            home_dir: None,
            allowed_loopback_ports: Vec::new(),
            allow_local_loopback: false,
            forward_host_ports: Vec::new(),
            unix_socket_dir: None,
            listeners: Vec::new(),
            helper_path: None,
            process_group: None,
        };

        let cfg = build_appcontainer_config(&prepared, &host_env);
        assert_eq!(cfg.read_roots, vec![r"C:\tools\bin".to_owned()]);
        assert_eq!(cfg.deny_write_roots, vec![r"C:\work\.git".to_owned()]);
    }
}
