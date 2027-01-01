//! macOS Seatbelt (`/usr/bin/sandbox-exec`) confinement driver.

use std::collections::BTreeSet;
use std::path::Path;

use crate::drivers::{BoxFuture, PreparedSpawn, SandboxDriver, is_executable_at};
use crate::error::SandboxError;
use crate::loopback::LoopbackListenerSet;
use crate::process::{ConfinedChild, ProcessSpawnRequest};
use crate::types::{NetworkPolicy, SandboxCapabilities, SandboxMechanism};

/// Inputs used to synthesize a macOS Seatbelt SBPL profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacSeatbeltProfileInput {
    pub network: NetworkPolicy,
    pub read_roots: Vec<String>,
    pub writable_dirs: Vec<String>,
    pub strict_deny_write_roots: Vec<String>,
    pub default_deny_parent_roots: Vec<String>,
    pub read_only_paths: Vec<String>,
    pub allowed_loopback_ports: Vec<u16>,
    pub allow_local_loopback: bool,
    pub unix_socket_dir: Option<String>,
    pub loopback_listener_ports: Vec<u16>,
}

fn sbpl_quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

fn subpath_list(entries: &[String]) -> String {
    entries
        .iter()
        .map(|p| format!("(subpath {})", sbpl_quote(p)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn literal_list(entries: &[String]) -> String {
    entries
        .iter()
        .map(|p| format!("(literal {})", sbpl_quote(p)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn append_network_rules(rules: &mut Vec<String>, input: &MacSeatbeltProfileInput) {
    let listener_ports: Vec<u16> = input
        .loopback_listener_ports
        .iter()
        .copied()
        .filter(|&p| p > 0)
        .collect();

    match &input.network {
        NetworkPolicy::Online { .. } => {
            let mut outbound_ports = Vec::new();
            let mut seen = BTreeSet::new();
            for &port in input
                .allowed_loopback_ports
                .iter()
                .chain(listener_ports.iter())
            {
                if port > 0 && seen.insert(port) {
                    outbound_ports.push(port);
                }
            }

            let mut outbound_targets = vec!["(remote tcp \"*:443\")".to_owned()];
            if input.allow_local_loopback {
                outbound_targets.push("(remote tcp \"localhost:*\")".to_owned());
            } else {
                for port in outbound_ports {
                    outbound_targets.push(format!("(remote tcp \"localhost:{port}\")"));
                }
            }
            outbound_targets.push("(literal \"/private/var/run/mDNSResponder\")".to_owned());

            rules.push(format!(
                "(allow network-outbound {})",
                outbound_targets.join(" ")
            ));
            if input.allow_local_loopback {
                rules.push("(allow network-bind (local tcp \"localhost:*\"))".to_owned());
                rules.push("(allow network-inbound (local tcp \"localhost:*\"))".to_owned());
            } else if !listener_ports.is_empty() {
                let inbound = listener_ports
                    .iter()
                    .map(|p| format!("(local tcp \"localhost:{p}\")"))
                    .collect::<Vec<_>>()
                    .join(" ");
                rules.push(format!("(allow network-inbound {inbound})"));
            }
            rules.push(
                "(allow mach-lookup (global-name \"com.apple.dnssd.service\") (global-name \"com.apple.trustd.agent\") (global-name \"com.apple.SecurityServer\"))"
                    .to_owned(),
            );
        }
        NetworkPolicy::Loopback { .. } => {
            rules.push("(deny network*)".to_owned());
            rules.push("(allow network-bind (local ip \"localhost:*\"))".to_owned());
            rules.push("(allow network-inbound (local ip \"localhost:*\"))".to_owned());
            rules.push("(allow network-outbound (remote ip \"localhost:*\"))".to_owned());
        }
        NetworkPolicy::None { .. } => {
            rules.push("(deny network*)".to_owned());
            if !listener_ports.is_empty() {
                let outbound = listener_ports
                    .iter()
                    .map(|p| format!("(remote tcp \"localhost:{p}\")"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let inbound = listener_ports
                    .iter()
                    .map(|p| format!("(local tcp \"localhost:{p}\")"))
                    .collect::<Vec<_>>()
                    .join(" ");
                rules.push(format!("(allow network-outbound {outbound})"));
                rules.push(format!("(allow network-inbound {inbound})"));
            }
        }
    }
}

/// Generate a deny-default macOS Seatbelt SBPL profile from normalized policy inputs.
pub fn build_mac_seatbelt_profile(input: &MacSeatbeltProfileInput) -> String {
    let mut rules: Vec<String> = vec![
        "(version 1)".to_owned(),
        "(deny default)".to_owned(),
        "(allow process-exec process-fork sysctl-read file-read-metadata)".to_owned(),
        "(allow file-read* (literal \"/\"))".to_owned(),
        "(allow signal (target same-sandbox))".to_owned(),
    ];

    if !input.read_roots.is_empty() {
        rules.push(format!(
            "(allow file-read* file-map-executable {})",
            subpath_list(&input.read_roots)
        ));
    }

    if !input.default_deny_parent_roots.is_empty() {
        rules.push(format!(
            "(deny file-write* {})",
            subpath_list(&input.default_deny_parent_roots)
        ));
    }

    if !input.writable_dirs.is_empty() {
        rules.push(format!(
            "(allow file-read* file-map-executable file-write* {})",
            subpath_list(&input.writable_dirs)
        ));
    }

    rules.push("(allow file-write-data (literal \"/dev/null\"))".to_owned());
    rules.push("(allow pseudo-tty)".to_owned());
    rules.push(
        "(allow file-read-data file-write-data file-ioctl (literal \"/dev/ptmx\"))".to_owned(),
    );
    rules.push(
        "(allow file-read-data file-write-data file-ioctl (require-all (regex #\"^/dev/ttys[0-9]+$\") (extension \"com.apple.sandbox.pty\")))"
            .to_owned(),
    );
    rules.push("(deny file-link)".to_owned());
    if !input.writable_dirs.is_empty() {
        rules.push(format!(
            "(allow file-link {})",
            subpath_list(&input.writable_dirs)
        ));
    }

    let mut deny_subpaths: Vec<String> =
        Vec::with_capacity(input.strict_deny_write_roots.len() + input.read_only_paths.len());
    deny_subpaths.extend(input.strict_deny_write_roots.iter().cloned());
    deny_subpaths.extend(input.read_only_paths.iter().cloned());

    if !deny_subpaths.is_empty() || !input.writable_dirs.is_empty() {
        let mut parts = Vec::new();
        if !input.writable_dirs.is_empty() {
            parts.push(literal_list(&input.writable_dirs));
        }
        if !deny_subpaths.is_empty() {
            parts.push(subpath_list(&deny_subpaths));
        }
        rules.push(format!("(deny file-write* {})", parts.join(" ")));
    }
    if !deny_subpaths.is_empty() {
        rules.push(format!("(deny file-link {})", subpath_list(&deny_subpaths)));
    }

    append_network_rules(&mut rules, input);

    if let Some(ref sock_dir) = input.unix_socket_dir {
        let socket_paths = format!("(subpath {})", sbpl_quote(sock_dir));
        rules.push("(allow system-socket (socket-domain AF_UNIX))".to_owned());
        rules.push(format!(
            "(allow network-bind (local unix-socket {socket_paths}))"
        ));
        rules.push(format!(
            "(allow network-outbound (remote unix-socket {socket_paths}))"
        ));
    }

    rules.join("\n")
}

/// macOS Seatbelt (`/usr/bin/sandbox-exec`) confinement driver.
#[derive(Debug, Default, Clone, Copy)]
pub struct SeatbeltDriver;

impl SeatbeltDriver {
    /// Create a new [`SeatbeltDriver`].
    pub const fn new() -> Self {
        Self
    }
}

fn paths_to_strings(paths: &[std::path::PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

impl SandboxDriver for SeatbeltDriver {
    fn mechanism(&self) -> SandboxMechanism {
        SandboxMechanism::Seatbelt
    }

    fn confined(&self) -> bool {
        true
    }

    fn capabilities(&self) -> SandboxCapabilities {
        SandboxCapabilities {
            loopback: true,
            forward_host_ports: true,
            loopback_listeners: true,
        }
    }

    fn check_available(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
        Box::pin(async {
            if !cfg!(target_os = "macos") {
                return Err(SandboxError::DriverUnavailable(format!(
                    "Seatbelt confinement is only available on macOS (current OS: {})",
                    std::env::consts::OS
                )));
            }
            if !is_executable_at(Path::new("/usr/bin/sandbox-exec")) {
                return Err(SandboxError::DriverUnavailable(
                    "macOS confinement requires /usr/bin/sandbox-exec".to_owned(),
                ));
            }
            Ok(())
        })
    }

    fn spawn(&self, prepared: PreparedSpawn) -> BoxFuture<'_, Result<ConfinedChild, SandboxError>> {
        Box::pin(async move {
            let loopback = LoopbackListenerSet::open(&prepared.listeners)?;
            let sbpl = build_mac_seatbelt_profile(&MacSeatbeltProfileInput {
                network: prepared.request.network.clone(),
                read_roots: paths_to_strings(&prepared.fs.read_roots),
                writable_dirs: paths_to_strings(&prepared.fs.writable_dirs),
                strict_deny_write_roots: paths_to_strings(&prepared.fs.strict_deny_write_roots),
                default_deny_parent_roots: paths_to_strings(&prepared.fs.default_deny_parent_roots),
                read_only_paths: paths_to_strings(&prepared.fs.read_only_paths),
                allowed_loopback_ports: prepared.allowed_loopback_ports.clone(),
                allow_local_loopback: prepared.allow_local_loopback,
                unix_socket_dir: prepared
                    .unix_socket_dir
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                loopback_listener_ports: loopback.ports(),
            });

            let mut env = prepared.env;
            env.extend(loopback.environment());

            let mut args = Vec::with_capacity(3 + prepared.target_args.len());
            args.push("-p".to_owned());
            args.push(sbpl);
            args.push(prepared.target_command);
            args.extend(prepared.target_args);

            ConfinedChild::spawn(ProcessSpawnRequest {
                command: "/usr/bin/sandbox-exec".to_owned(),
                args,
                cwd: prepared.cwd,
                env,
                timeout: prepared.request.timeout,
                kill_grace: prepared.request.kill_grace,
                #[cfg(unix)]
                inherited_fds: loopback.into_owned_fds(),
                process_group: prepared.process_group,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn golden_seatbelt_profiles_match_v025_byte_for_byte() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("fixtures")
            .join("golden")
            .join("sandbox")
            .join("seatbelt-profiles.json");
        let raw = std::fs::read_to_string(&fixture_path)
            .expect("fixtures/golden/sandbox/seatbelt-profiles.json should exist");
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let cases = doc["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 6);

        let str_list = |v: &serde_json::Value| -> Vec<String> {
            v.as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        let port_list = |v: &serde_json::Value| -> Vec<u16> {
            v.as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_i64)
                        .filter(|&p| (1..=65535).contains(&p))
                        .filter_map(|p| u16::try_from(p).ok())
                        .collect()
                })
                .unwrap_or_default()
        };

        for case in cases {
            let id = case["id"].as_str().unwrap();
            let inp = &case["input"];
            let mode = inp["network"]["mode"].as_str().unwrap();
            let network = match mode {
                "online" => NetworkPolicy::online(),
                "loopback" => NetworkPolicy::loopback(),
                _ => NetworkPolicy::none(),
            };
            let profile = build_mac_seatbelt_profile(&MacSeatbeltProfileInput {
                network,
                read_roots: str_list(&inp["readRoots"]),
                writable_dirs: str_list(&inp["writableDirs"]),
                strict_deny_write_roots: str_list(&inp["strictDenyWriteRoots"]),
                default_deny_parent_roots: str_list(&inp["defaultDenyParentRoots"]),
                read_only_paths: str_list(&inp["readOnlyPaths"]),
                allowed_loopback_ports: port_list(&inp["allowedLoopbackPorts"]),
                allow_local_loopback: inp["allowLocalLoopback"].as_bool().unwrap_or(false),
                unix_socket_dir: inp["unixSocketDir"].as_str().map(ToOwned::to_owned),
                loopback_listener_ports: port_list(&inp["loopbackListenerPorts"]),
            });
            let expected = case["expectedProfile"].as_str().unwrap();
            assert_eq!(
                profile, expected,
                "Seatbelt golden mismatch for case `{id}`"
            );
        }
    }
}
