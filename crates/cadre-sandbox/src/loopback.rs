//! Native `socket2` loopback listener binding (`127.0.0.1:0`), direct blocking-mode
//! configuration (`set_nonblocking(false)`), and `OwnedFd` handoff.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddrV4};
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd, RawFd};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::error::SandboxError;
use crate::types::LoopbackListener;

/// Environment variable containing a JSON map of listener name -> bound loopback TCP port.
pub const LOOPBACK_LISTENER_PORTS_ENV: &str = "CADRE_LOOPBACK_PORTS";

/// Validate and deduplicate host ports requested for `NetworkPolicy::Loopback { forward_host_ports }`.
pub fn validate_forward_host_ports(ports: &[u16]) -> Result<Vec<u16>, SandboxError> {
    let mut unique = Vec::with_capacity(ports.len());
    let mut seen = BTreeSet::new();
    for &port in ports {
        if port == 0 {
            return Err(SandboxError::PolicyDenied(
                "Invalid forward_host_ports entry: 0".to_owned(),
            ));
        }
        if seen.insert(port) {
            unique.push(port);
        }
    }
    Ok(unique)
}

/// Validate a listener name against `^[A-Za-z][A-Za-z0-9_.-]{0,63}$`.
pub fn is_valid_listener_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Validate loopback listener declarations before binding sockets.
pub fn validate_loopback_listeners(requests: &[LoopbackListener]) -> Result<(), SandboxError> {
    let mut names = BTreeSet::new();
    for req in requests {
        if !is_valid_listener_name(&req.name) {
            return Err(SandboxError::PolicyDenied(format!(
                "Invalid loopback listener name: {}",
                req.name
            )));
        }
        if !names.insert(req.name.as_str()) {
            return Err(SandboxError::PolicyDenied(format!(
                "Duplicate loopback listener name: {}",
                req.name
            )));
        }
        if let Some(host) = &req.host
            && host != "127.0.0.1"
        {
            return Err(SandboxError::PolicyDenied(format!(
                "Unsupported loopback listener host: {host}"
            )));
        }
    }
    Ok(())
}

/// A pre-bound loopback TCP listener socket ready for child FD handoff.
#[derive(Debug)]
pub struct LoopbackListenerHandle {
    pub name: String,
    pub port: u16,
    /// Keeps the bound listening socket alive until dropped or handed off on Unix.
    #[cfg_attr(not(unix), allow(dead_code))]
    socket: Socket,
}

impl LoopbackListenerHandle {
    /// Convert this listener into an owned Unix file descriptor for child inheritance.
    #[cfg(unix)]
    pub fn into_owned_fd(self) -> OwnedFd {
        OwnedFd::from(self.socket)
    }

    /// Inspect the raw Unix file descriptor.
    #[cfg(unix)]
    pub fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }
}

/// Set of pre-bound loopback listeners with generated `LISTEN_FDS` / `CADRE_LOOPBACK_PORTS` env.
#[derive(Debug)]
pub struct LoopbackListenerSet {
    listeners: Vec<LoopbackListenerHandle>,
}

impl LoopbackListenerSet {
    /// Bind an ephemeral `127.0.0.1:0` listening socket in blocking mode for each request.
    pub fn open(requests: &[LoopbackListener]) -> Result<Self, SandboxError> {
        validate_loopback_listeners(requests)?;
        let mut listeners = Vec::with_capacity(requests.len());

        for req in requests {
            let socket =
                Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).map_err(|err| {
                    SandboxError::ProcessFailed(format!(
                        "failed to create loopback socket `{}`: {err}",
                        req.name
                    ))
                })?;
            socket.set_nonblocking(false).map_err(|err| {
                SandboxError::ProcessFailed(format!(
                    "failed to set blocking mode on loopback listener `{}`: {err}",
                    req.name
                ))
            })?;
            let bind_addr = SockAddr::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
            socket.bind(&bind_addr).map_err(|err| {
                SandboxError::ProcessFailed(format!(
                    "failed to bind loopback listener `{}`: {err}",
                    req.name
                ))
            })?;
            socket.listen(128).map_err(|err| {
                SandboxError::ProcessFailed(format!(
                    "failed to listen on loopback listener `{}`: {err}",
                    req.name
                ))
            })?;
            let local_addr = socket.local_addr().map_err(|err| {
                SandboxError::ProcessFailed(format!(
                    "failed to inspect local address for `{}`: {err}",
                    req.name
                ))
            })?;
            let port = local_addr
                .as_socket_ipv4()
                .ok_or_else(|| {
                    SandboxError::ProcessFailed(format!(
                        "loopback listener `{}` has no IPv4 address",
                        req.name
                    ))
                })?
                .port();

            listeners.push(LoopbackListenerHandle {
                name: req.name.clone(),
                port,
                socket,
            });
        }

        Ok(Self { listeners })
    }

    /// Borrow all bound listener handles.
    pub fn listeners(&self) -> &[LoopbackListenerHandle] {
        &self.listeners
    }

    /// Bound local ports in declaration order.
    pub fn ports(&self) -> Vec<u16> {
        self.listeners.iter().map(|l| l.port).collect()
    }

    /// Environment variables describing inherited listener FDs (`LISTEN_FDS`,
    /// `LISTEN_FDNAMES`, `CADRE_LOOPBACK_PORTS`).
    pub fn environment(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        if self.listeners.is_empty() {
            return env;
        }
        let mut ports_map = serde_json::Map::with_capacity(self.listeners.len());
        let mut names = Vec::with_capacity(self.listeners.len());
        for listener in &self.listeners {
            names.push(listener.name.as_str());
            ports_map.insert(
                listener.name.clone(),
                serde_json::Value::Number(serde_json::Number::from(listener.port)),
            );
        }
        env.insert("LISTEN_FDS".to_owned(), self.listeners.len().to_string());
        env.insert("LISTEN_FDNAMES".to_owned(), names.join(":"));
        env.insert(
            LOOPBACK_LISTENER_PORTS_ENV.to_owned(),
            serde_json::Value::Object(ports_map).to_string(),
        );
        env
    }

    /// Consume this set and yield owned Unix file descriptors in declaration order.
    #[cfg(unix)]
    pub fn into_owned_fds(self) -> Vec<OwnedFd> {
        self.listeners
            .into_iter()
            .map(LoopbackListenerHandle::into_owned_fd)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_forward_ports_and_listener_names() {
        assert_eq!(
            validate_forward_host_ports(&[4000, 8080, 4000]).unwrap(),
            vec![4000, 8080]
        );
        assert_eq!(
            validate_forward_host_ports(&[0]).unwrap_err().code(),
            "SANDBOX_POLICY_DENIED"
        );

        assert!(validate_loopback_listeners(&[LoopbackListener::new("mcp")]).is_ok());
        assert_eq!(
            validate_loopback_listeners(&[LoopbackListener::new("1invalid")])
                .unwrap_err()
                .code(),
            "SANDBOX_POLICY_DENIED"
        );
        assert_eq!(
            validate_loopback_listeners(&[
                LoopbackListener::new("dup"),
                LoopbackListener::new("dup"),
            ])
            .unwrap_err()
            .code(),
            "SANDBOX_POLICY_DENIED"
        );
        assert_eq!(
            validate_loopback_listeners(&[LoopbackListener {
                name: "badhost".to_owned(),
                host: Some("0.0.0.0".to_owned()),
            }])
            .unwrap_err()
            .code(),
            "SANDBOX_POLICY_DENIED"
        );
    }

    #[test]
    fn opens_blocking_loopback_listeners_and_formats_env() {
        let set = LoopbackListenerSet::open(&[
            LoopbackListener::new("mcp"),
            LoopbackListener::new("health"),
        ])
        .unwrap();
        let ports = set.ports();
        assert_eq!(ports.len(), 2);
        assert!(ports[0] > 0 && ports[1] > 0);
        assert_ne!(ports[0], ports[1]);

        let env = set.environment();
        assert_eq!(env.get("LISTEN_FDS").map(String::as_str), Some("2"));
        assert_eq!(
            env.get("LISTEN_FDNAMES").map(String::as_str),
            Some("mcp:health")
        );
        let parsed: serde_json::Value =
            serde_json::from_str(env.get(LOOPBACK_LISTENER_PORTS_ENV).unwrap()).unwrap();
        assert_eq!(parsed["mcp"].as_u64(), Some(u64::from(ports[0])));
        assert_eq!(parsed["health"].as_u64(), Some(u64::from(ports[1])));

        #[cfg(unix)]
        {
            let fds = set.into_owned_fds();
            assert_eq!(fds.len(), 2);
            // Convert one FD into a std TcpListener and verify it accepts a real connection.
            let listener = std::net::TcpListener::from(fds.into_iter().next().unwrap());
            let addr = listener.local_addr().unwrap();
            assert_eq!(addr.port(), ports[0]);
            let client = std::net::TcpStream::connect(addr).unwrap();
            let (_server_stream, _) = listener.accept().unwrap();
            drop(client);
        }
    }
}
