//! Authorization and per-launch grant selection.
use super::grants::{below, check_mount_aliases, pin, private_directory, validate_mounts};
use super::{Effective, Launch, Policy, Sandbox, Tool, denied};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::Metadata;
use std::io;
use std::path::{Component, Path};
use std::sync::Arc;

pub(super) fn valid_name(name: &str, extra: &[u8]) -> bool {
    (1..=128).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') || extra.contains(&byte)
        })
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

fn reserved(name: &str) -> bool {
    #[cfg(windows)]
    let name = name.to_uppercase();
    #[cfg(windows)]
    let name = name.as_str();
    const COMMON: &[&str] = &[
        "HOME",
        "PATH",
        "TMPDIR",
        "PWD",
        "CADRE_WORK",
        "CADRE_CANDIDATE",
        "CADRE_INPUTS",
        "CADRE_TOOLS",
        "CADRE_EVIDENCE",
        "CADRE_SERVICES",
    ];
    const WINDOWS: &[&str] = &[
        "USERPROFILE",
        "TEMP",
        "TMP",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "APPDATA",
        "LOCALAPPDATA",
    ];
    COMMON.contains(&name)
        || name.starts_with("CADRE_SERVICE_")
        || (cfg!(target_os = "macos") && name.starts_with("DYLD_"))
        || (cfg!(windows) && WINDOWS.contains(&name))
}

impl Sandbox {
    pub fn new(mut policy: Policy) -> io::Result<Arc<Self>> {
        if policy
            .max_result_bytes
            .is_some_and(|n| n == 0 || n > (u32::MAX as usize - 65536) / 6)
        {
            return Err(denied("invalid result budget"));
        }
        if !policy.tools.is_empty() && (policy.tool.is_some() || !policy.environment.is_empty()) {
            return Err(denied(
                "named tools cannot inherit a default tool or environment",
            ));
        }
        if policy.tools.keys().any(|name| !valid_name(name, b".")) {
            return Err(denied("invalid tool name"));
        }
        validate_mounts(&policy)?;
        for (name, service) in &policy.services {
            service.validate(name)?;
        }
        let root = pin(&policy.root, Metadata::is_dir)?;
        // The empty key is reserved for the original, unnamed /tool grant.
        if let Some(executable) = policy.tool.take() {
            policy.tools.insert(
                String::new(),
                Tool {
                    executable,
                    environment: std::mem::take(&mut policy.environment),
                },
            );
        }
        let mut tools = BTreeMap::new();
        for tool in policy.tools.values() {
            if !tools.contains_key(&tool.executable) {
                tools.insert(
                    tool.executable.clone(),
                    pin(&tool.executable, Metadata::is_file)?,
                );
            }
        }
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
        if logs.is_some()
            || command_logs.is_some()
            || !inputs.is_empty()
            || !toolchains.is_empty()
            || !tools.is_empty()
        {
            check_mount_aliases(
                std::iter::once(&root)
                    .chain(tools.values())
                    .chain(inputs.values())
                    .chain(toolchains.values())
                    .chain(&logs)
                    .chain(&command_logs),
            )?;
        }
        if policy
            .environment
            .iter()
            .chain(policy.tools.values().flat_map(|tool| &tool.environment))
            .any(|(name, value)| {
                name.is_empty()
                    || name.contains(['=', '\0'])
                    || value.contains('\0')
                    || reserved(name)
            })
        {
            return Err(denied("invalid or reserved environment key"));
        }
        Ok(Arc::new(Self {
            root,
            tools,
            inputs,
            toolchains,
            logs,
            command_logs,
            policy,
        }))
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
                Component::Normal(name) => name.eq_ignore_ascii_case(".git"),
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
            self.resolve_program(&self.policy.services[name].program, &[])?;
        }
        Ok(Effective {
            program: self.resolve_program(&launch.program, &toolchains)?,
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
}
