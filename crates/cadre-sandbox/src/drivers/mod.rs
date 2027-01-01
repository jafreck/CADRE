//! Pluggable confinement driver trait (`SandboxDriver`) and built-in drivers.

pub mod appcontainer;
pub mod bwrap;
pub mod direct;
#[cfg(feature = "docker")]
pub mod docker;
pub mod seatbelt;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use crate::error::SandboxError;
use crate::policy::ResolvedFsPolicy;
use crate::process::{ConfinedChild, ProcessGroup};
use crate::types::{LoopbackListener, SandboxCapabilities, SandboxMechanism, SpawnRequest};

/// Heap-allocated `Send` future used for object-safe `SandboxDriver` trait methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Kind of confinement verification check executed by `Sandbox::verify()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeKind {
    /// Attempt to write `"ok"` to `path`.
    Write { path: PathBuf },
    /// Attempt to open a TCP connection to `host:port` within `timeout_ms`.
    Connect {
        host: String,
        port: u16,
        timeout_ms: u64,
    },
}

/// Custom probe command builder callback.
pub type ProbeCommandBuilder = Arc<dyn Fn(&ProbeKind) -> (String, Vec<String>) + Send + Sync>;

/// Strategy used by `Sandbox::verify()` to execute confinement probes under a driver.
#[derive(Clone)]
pub enum ProbeStrategy {
    /// Use the host `cadre-helper probe` binary (zero Node.js/Python dependency).
    NativeHelper,
    /// Auto-detect a container-native runtime (`sh` → `python3` → `node`) inside the container.
    ContainerAutoFallback,
    /// Invoke a caller-configured probe command builder.
    Custom(ProbeCommandBuilder),
}

impl fmt::Debug for ProbeStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NativeHelper => f.write_str("ProbeStrategy::NativeHelper"),
            Self::ContainerAutoFallback => f.write_str("ProbeStrategy::ContainerAutoFallback"),
            Self::Custom(_) => f.write_str("ProbeStrategy::Custom(..)"),
        }
    }
}

/// Fully validated, normalized execution context handed to a [`SandboxDriver`].
#[derive(Debug)]
pub struct PreparedSpawn {
    pub request: SpawnRequest,
    pub cwd: PathBuf,
    pub target_command: String,
    pub target_args: Vec<String>,
    pub fs: ResolvedFsPolicy,
    pub env: BTreeMap<String, String>,
    pub extra_path: Vec<PathBuf>,
    pub invocation_dir: Option<PathBuf>,
    pub scratch_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub allowed_loopback_ports: Vec<u16>,
    pub allow_local_loopback: bool,
    pub forward_host_ports: Vec<u16>,
    pub unix_socket_dir: Option<PathBuf>,
    pub listeners: Vec<LoopbackListener>,
    pub helper_path: Option<PathBuf>,
    pub process_group: Option<ProcessGroup>,
}

/// Platform or container confinement backend implementing [`Sandbox::spawn()`](crate::Sandbox).
pub trait SandboxDriver: Send + Sync + fmt::Debug {
    /// Stable mechanism identifier (`seatbelt`, `bwrap`, `appcontainer`, `docker`, `direct`).
    fn mechanism(&self) -> SandboxMechanism;

    /// Whether this driver enforces OS/container confinement (`false` only for `DirectDriver`).
    fn confined(&self) -> bool;

    /// Network and loopback features supported by this driver.
    fn capabilities(&self) -> SandboxCapabilities;

    /// Verification probe strategy used by `Sandbox::verify()`.
    fn probe_strategy(&self) -> ProbeStrategy {
        ProbeStrategy::NativeHelper
    }

    /// Check that the underlying OS facility or runtime is installed and usable.
    fn check_available(&self) -> BoxFuture<'_, Result<(), SandboxError>>;

    /// Spawn a live [`ConfinedChild`] enforcing the policy described in `prepared`.
    fn spawn(&self, prepared: PreparedSpawn) -> BoxFuture<'_, Result<ConfinedChild, SandboxError>>;
}

/// Build a container-native probe command for `sh`, `python3`, or `node`.
pub fn build_container_probe_command(runtime: &str, kind: &ProbeKind) -> (String, Vec<String>) {
    match runtime {
        "python3" | "python" => build_python_probe(runtime, kind),
        "node" => build_node_probe(kind),
        _ => build_sh_probe(runtime, kind),
    }
}

fn build_python_probe(runtime: &str, kind: &ProbeKind) -> (String, Vec<String>) {
    match kind {
        ProbeKind::Write { path } => (
            runtime.to_owned(),
            vec![
                "-c".to_owned(),
                "import sys; open(sys.argv[1], 'w').write('ok')".to_owned(),
                path.to_string_lossy().into_owned(),
            ],
        ),
        ProbeKind::Connect {
            host,
            port,
            timeout_ms,
        } => {
            let timeout_secs = f64::from(u32::try_from(*timeout_ms).unwrap_or(3_000)) / 1000.0;
            (
                runtime.to_owned(),
                vec![
                    "-c".to_owned(),
                    format!(
                        "import socket,sys\n\
                         s=socket.socket()\n\
                         s.settimeout({timeout_secs})\n\
                         try:\n\
                          s.connect((sys.argv[1], int(sys.argv[2])))\n\
                          s.close()\n\
                          sys.exit(0)\n\
                         except Exception:\n\
                          sys.exit(42)"
                    ),
                    host.clone(),
                    port.to_string(),
                ],
            )
        }
    }
}

fn build_node_probe(kind: &ProbeKind) -> (String, Vec<String>) {
    match kind {
        ProbeKind::Write { path } => (
            "node".to_owned(),
            vec![
                "-e".to_owned(),
                "require('node:fs').writeFileSync(process.argv[1], 'ok')".to_owned(),
                path.to_string_lossy().into_owned(),
            ],
        ),
        ProbeKind::Connect {
            host,
            port,
            timeout_ms,
        } => (
            "node".to_owned(),
            vec![
                "-e".to_owned(),
                format!(
                    "const net=require('node:net');\
                     const s=net.connect({{host:process.argv[1],port:Number(process.argv[2])}});\
                     s.on('connect',()=>{{s.destroy();process.exit(0);}});\
                     s.on('error',()=>process.exit(42));\
                     setTimeout(()=>process.exit(43),{timeout_ms});"
                ),
                host.clone(),
                port.to_string(),
            ],
        ),
    }
}

fn build_sh_probe(runtime: &str, kind: &ProbeKind) -> (String, Vec<String>) {
    match kind {
        ProbeKind::Write { path } => (
            runtime.to_owned(),
            vec![
                "-c".to_owned(),
                "printf ok > \"$1\"".to_owned(),
                "cadre-probe".to_owned(),
                path.to_string_lossy().into_owned(),
            ],
        ),
        ProbeKind::Connect {
            host,
            port,
            timeout_ms,
        } => {
            let secs = (*timeout_ms).div_ceil(1000).max(1);
            (
                runtime.to_owned(),
                vec![
                    "-c".to_owned(),
                    format!(
                        "if command -v python3 >/dev/null 2>&1; then \
                           python3 -c \"import socket,sys; s=socket.socket(); s.settimeout({secs}); s.connect((sys.argv[1], int(sys.argv[2]))); s.close()\" \"$1\" \"$2\"; \
                         elif command -v node >/dev/null 2>&1; then \
                           node -e \"const net=require('node:net'); const s=net.connect({{host:process.argv[1],port:Number(process.argv[2])}}); s.on('connect',()=>{{s.destroy();process.exit(0);}}); s.on('error',()=>process.exit(42)); setTimeout(()=>process.exit(43),{timeout_ms});\" \"$1\" \"$2\"; \
                         elif command -v bash >/dev/null 2>&1; then \
                           bash -c 'exec 3<>\"/dev/tcp/$1/$2\"' _ \"$1\" \"$2\"; \
                         else \
                           exit 42; \
                         fi"
                    ),
                    "cadre-probe".to_owned(),
                    host.clone(),
                    port.to_string(),
                ],
            )
        }
    }
}

/// Merge `extra_path` ahead of an existing `PATH` string, deduplicating entries.
pub(crate) fn prepend_path_entries(existing: Option<&str>, extra_path: &[PathBuf]) -> String {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for p in extra_path {
        if !p.as_os_str().is_empty() && seen.insert(p.clone()) {
            out.push(p.clone());
        }
    }
    if let Some(raw) = existing {
        for p in std::env::split_paths(raw) {
            if !p.as_os_str().is_empty() && seen.insert(p.clone()) {
                out.push(p);
            }
        }
    }
    std::env::join_paths(&out)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Helper to check whether `path` is executable (Unix) or readable file (Windows).
#[allow(dead_code)]
pub(crate) fn is_executable_at(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}
