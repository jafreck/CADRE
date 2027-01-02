//! Authorization, descriptor pinning and per-launch grant selection.
use super::{RUNTIME, Sandbox, Service, denied};
use rustix::fs::{AtFlags, Mode, OFlags, ResolveFlags, StatxFlags, openat2, statx};
use rustix::io::Errno;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub root: PathBuf,
    #[serde(rename = "transcriptDirectory")]
    pub transcript_directory: Option<PathBuf>,
    #[serde(rename = "commandDirectory")]
    pub command_directory: Option<PathBuf>,
    #[serde(rename = "maxResultBytes")]
    pub max_result_bytes: Option<usize>,
    #[serde(default)]
    pub writable: bool,
    #[serde(default)]
    pub network: bool,
    pub tool: Option<PathBuf>,
    #[serde(default)]
    pub inputs: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub toolchains: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Launch {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub directory: Option<PathBuf>,
    pub writable: Option<bool>,
    pub network: Option<bool>,
    pub timeout_ms: Option<u32>,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub toolchains: Vec<String>,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub scratch: bool,
    pub log: Option<String>,
}

impl Launch {
    pub fn new(program: &str, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            directory: None,
            writable: None,
            network: None,
            timeout_ms: None,
            inputs: Vec::new(),
            toolchains: Vec::new(),
            evidence: Vec::new(),
            services: Vec::new(),
            scratch: false,
            log: None,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Effective {
    pub directory: PathBuf,
    pub writable: bool,
    pub network: bool,
    pub timeout_ms: u32,
    pub inputs: Vec<String>,
    pub toolchains: Vec<String>,
    pub evidence: Vec<String>,
    pub services: Vec<String>,
    pub scratch: bool,
}

fn pin(path: &Path, valid: fn(&Metadata) -> bool) -> io::Result<File> {
    if !path.is_absolute()
        || path.parent().is_none()
        || path.canonicalize()?.as_os_str() != path.as_os_str()
    {
        return Err(denied("authorization requires a canonical non-root path"));
    }
    let file = File::from(openat2(
        rustix::fs::CWD,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?);
    let meta = file.metadata()?;
    if !valid(&meta) || (meta.is_file() && meta.nlink() != 1) {
        return Err(denied("invalid authorized file type"));
    }
    Ok(file)
}

pub(super) fn private_directory(path: &Path) -> io::Result<File> {
    pin(path, |meta| {
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o7777 == 0o700
    })
}

pub(super) fn below(root: &File, path: &Path) -> Result<File, Errno> {
    openat2(
        root,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .map(File::from)
}

pub(super) fn valid_name(name: &str, extra: &[u8]) -> bool {
    (1..=128).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') || extra.contains(&byte)
        })
}

fn validate_mounts(policy: &Policy) -> io::Result<()> {
    let mut reserved = vec![policy.root.as_path()];
    reserved.extend(policy.tool.as_deref());
    reserved.extend(RUNTIME.map(Path::new));
    for path in policy
        .transcript_directory
        .iter()
        .chain(&policy.command_directory)
        .chain(policy.inputs.values())
        .chain(policy.toolchains.values())
    {
        if path.parent() == Some(Path::new("/"))
            || std::env::var_os("HOME").is_some_and(|home| path == Path::new(&home))
            || ["/dev", "/proc", "/sys", "/run", "/etc", "/boot"]
                .iter()
                .any(|root| path.starts_with(root))
            || path.iter().any(|part| {
                matches!(
                    part.to_str(),
                    Some(".git" | ".ssh" | ".gnupg" | ".aws" | ".kube" | ".docker")
                )
            })
            || reserved
                .iter()
                .any(|other| path.starts_with(other) || other.starts_with(path))
        {
            return Err(denied("expected separate, non-sensitive grants"));
        }
        reserved.push(path);
    }
    Ok(())
}

// Canonical paths cannot distinguish two bind mounts of the same tree.
// Require one view per filesystem so separate grants cannot alias each other.
pub(super) fn check_mount_aliases<'a>(files: impl Iterator<Item = &'a File>) -> io::Result<()> {
    let mut mounts = BTreeMap::new();
    for file in files {
        let stat = statx(file, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
        let device = (stat.stx_dev_major, stat.stx_dev_minor);
        if stat.stx_mask & StatxFlags::MNT_ID.bits() == 0
            || mounts
                .insert(device, stat.stx_mnt_id)
                .is_some_and(|id| id != stat.stx_mnt_id)
        {
            return Err(denied("ambiguous mount aliases"));
        }
    }
    Ok(())
}

fn select(names: &[String], allowed: impl Fn(&str) -> bool) -> io::Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !allowed(name) || !seen.insert(name) {
            return Err(denied("invalid, duplicate or unauthorized grant"));
        }
    }
    Ok(names.to_vec())
}

impl Sandbox {
    pub fn new(policy: Policy) -> io::Result<Arc<Self>> {
        if policy
            .max_result_bytes
            .is_some_and(|n| n == 0 || n > (u32::MAX as usize - 65536) / 6)
        {
            return Err(denied("invalid result budget"));
        }
        validate_mounts(&policy)?;
        for (name, service) in &policy.services {
            service.validate(name)?;
        }
        let root = pin(&policy.root, Metadata::is_dir)?;
        let tool = policy
            .tool
            .as_deref()
            .map(|p| pin(p, Metadata::is_file))
            .transpose()?;
        let logs = policy
            .transcript_directory
            .as_deref()
            .map(private_directory)
            .transpose()?;
        let command_logs = policy
            .command_directory
            .as_deref()
            .map(private_directory)
            .transpose()?;
        let mut inputs = BTreeMap::new();
        let mut toolchains = BTreeMap::new();
        for (name, path) in &policy.inputs {
            if !valid_name(name, b".") {
                return Err(denied("invalid input name"));
            }
            let file = pin(path, |meta| meta.is_file() || meta.is_dir())?;
            inputs.insert(name.clone(), file);
        }
        for (name, path) in &policy.toolchains {
            if !valid_name(name, b".") {
                return Err(denied("invalid toolchain name"));
            }
            let dir = pin(path, Metadata::is_dir)?;
            if !below(&dir, Path::new("bin"))?.metadata()?.is_dir() {
                return Err(denied("expected a toolchain bin directory"));
            }
            toolchains.insert(name.clone(), dir);
        }
        if logs.is_some() || command_logs.is_some() || !inputs.is_empty() || !toolchains.is_empty()
        {
            check_mount_aliases(
                std::iter::once(&root)
                    .chain(&tool)
                    .chain(inputs.values())
                    .chain(toolchains.values())
                    .chain(&logs)
                    .chain(&command_logs),
            )?;
        }
        if policy.environment.iter().any(|(name, value)| {
            name.is_empty()
                || name.contains(['=', '\0'])
                || value.contains('\0')
                || matches!(name.as_str(), "HOME" | "PATH" | "TMPDIR" | "PWD")
        }) {
            return Err(denied("invalid or reserved environment key"));
        }
        Ok(Arc::new(Self {
            root,
            tool,
            inputs,
            toolchains,
            logs,
            command_logs,
            policy,
        }))
    }

    pub(super) fn evidence(&self, id: &str) -> io::Result<[(File, &'static str); 2]> {
        let logs = self
            .command_logs
            .as_ref()
            .filter(|_| valid_name(id, b""))
            .ok_or_else(|| denied("invalid command evidence grant"))?;
        let dir = below(logs, Path::new(&format!("{id}.command")))?;
        let stream = |name| {
            let file = below(&dir, Path::new(name))?;
            let meta = file.metadata()?;
            if !meta.is_file() || meta.nlink() != 1 {
                return Err(denied("expected a finalized command stream"));
            }
            Ok((file, name))
        };
        Ok([stream("stdout")?, stream("stderr")?])
    }

    pub fn resolve(&self, launch: &Launch) -> io::Result<Effective> {
        let allow_write = self.policy.writable && !launch.scratch;
        let allow_network = self.policy.network && !launch.scratch;
        let writable = launch.writable.unwrap_or(allow_write);
        let network = launch.network.unwrap_or(allow_network);
        let timeout_ms = launch.timeout_ms.unwrap_or(30000);
        let directory = launch.directory.clone().unwrap_or_else(|| ".".into());
        if (network && !allow_network)
            || (writable && !allow_write)
            || (!launch.services.is_empty() && (writable || network || launch.services.len() > 3))
            || !(1..=3_600_000).contains(&timeout_ms)
            || launch.args.iter().any(|arg| arg.contains('\0'))
            || launch
                .log
                .as_ref()
                .is_some_and(|id| self.command_logs.is_none() || !valid_name(id, b""))
            || directory.components().any(|part| match part {
                Component::CurDir => false,
                Component::Normal(name) => name == ".git",
                _ => true,
            })
        {
            return Err(denied("launch exceeds authorized policy"));
        }
        let inputs = select(&launch.inputs, |name| self.inputs.contains_key(name))?;
        let toolchains = select(&launch.toolchains, |name| {
            self.toolchains.contains_key(name)
        })?;
        // Resolve before opening any recorder; pin again at spawn for the actual bind.
        let evidence = select(&launch.evidence, |id| self.evidence(id).is_ok())?;
        let services = select(&launch.services, |name| {
            self.policy.services.contains_key(name)
        })?;
        for name in &services {
            self.check_program(&self.policy.services[name].program, &[])?;
        }
        self.check_program(&launch.program, &toolchains)?;
        Ok(Effective {
            directory,
            writable,
            network,
            timeout_ms,
            inputs,
            toolchains,
            evidence,
            services,
            scratch: launch.scratch,
        })
    }

    fn check_program(&self, program: &str, toolchains: &[String]) -> io::Result<()> {
        let meta = if program == "/tool" {
            self.tool
                .as_ref()
                .ok_or_else(|| denied("missing tool grant"))?
                .metadata()?
        } else if Path::new(program).parent() == Some(Path::new("/usr/bin")) {
            Path::new(program).metadata()?
        } else if let Some((name, file)) = program
            .strip_prefix("/tools/")
            .and_then(|path| path.split_once("/bin/"))
        {
            if !toolchains.iter().any(|grant| grant == name) || !valid_name(file, b".+") {
                return Err(denied("expected a selected toolchain executable"));
            }
            below(&self.toolchains[name], &Path::new("bin").join(file))?.metadata()?
        } else {
            return Err(denied("expected a runtime program or authorized tool"));
        };
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            return Err(denied("not an executable file"));
        }
        Ok(())
    }
}
