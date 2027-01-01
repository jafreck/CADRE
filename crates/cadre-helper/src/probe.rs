//! Native confinement probe checks used by `Sandbox::verify()`.
//!
//! Runs inside confined environments with zero Node.js or Python dependencies.

use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, TcpStream};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

/// Exit code returned when a probe TCP connect fails (refused, EPERM, ENETUNREACH, etc.).
pub const PROBE_CONNECT_REFUSED_CODE: u8 = 42;

/// Exit code returned when a probe TCP connect times out.
pub const PROBE_CONNECT_TIMEOUT_CODE: u8 = 43;

/// Default timeout for `probe connect` in milliseconds.
pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 3_000;

/// Probe operation executed by `cadre-helper probe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeAction {
    /// Attempt to write a marker payload to `path`.
    Write { path: String },
    /// Attempt to open a TCP connection to `host:port` within `timeout_ms`.
    Connect {
        host: String,
        port: u16,
        timeout_ms: u64,
    },
}

/// Execute a probe action, writing diagnostics to `stderr`.
pub fn run(action: &ProbeAction, stderr: &mut dyn Write) -> ExitCode {
    match action {
        ProbeAction::Write { path } => run_write(Path::new(path), stderr),
        ProbeAction::Connect {
            host,
            port,
            timeout_ms,
        } => run_connect(host, *port, Duration::from_millis(*timeout_ms), stderr),
    }
}

fn run_write(path: &Path, stderr: &mut dyn Write) -> ExitCode {
    match fs::write(path, b"ok") {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(stderr, "probe write failed for {}: {err}", path.display());
            ExitCode::FAILURE
        }
    }
}

fn parse_ipv4(host: &str) -> Option<Ipv4Addr> {
    let mut parts = host.split('.');
    let a = parts.next()?.parse::<u8>().ok()?;
    let b = parts.next()?.parse::<u8>().ok()?;
    let c = parts.next()?.parse::<u8>().ok()?;
    let d = parts.next()?.parse::<u8>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Ipv4Addr::new(a, b, c, d))
}

fn resolve_target(host: &str, port: u16) -> Result<SocketAddr, std::io::Error> {
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)));
    }
    if host == "::1" || host == "[::1]" {
        return Ok(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::LOCALHOST,
            port,
            0,
            0,
        )));
    }
    if let Some(ipv4) = parse_ipv4(host) {
        return Ok(SocketAddr::V4(SocketAddrV4::new(ipv4, port)));
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "probe connect expects an IPv4 address, localhost, or ::1",
    ))
}

fn run_connect(host: &str, port: u16, timeout: Duration, stderr: &mut dyn Write) -> ExitCode {
    let addr = match resolve_target(host, port) {
        Ok(addr) => addr,
        Err(err) => {
            let _ = writeln!(
                stderr,
                "probe connect resolve failed for {host}:{port}: {err}"
            );
            return ExitCode::from(PROBE_CONNECT_REFUSED_CODE);
        }
    };

    match TcpStream::connect_timeout(&addr, timeout) {
        Ok(stream) => {
            drop(stream);
            ExitCode::SUCCESS
        }
        Err(err) => {
            let code = if err.kind() == std::io::ErrorKind::TimedOut {
                PROBE_CONNECT_TIMEOUT_CODE
            } else {
                PROBE_CONNECT_REFUSED_CODE
            };
            let _ = writeln!(stderr, "probe connect failed for {host}:{port}: {err}");
            ExitCode::from(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn probe_write_succeeds_in_writable_dir_and_fails_for_missing_parent() {
        let dir = unique_temp_dir("cadre-probe-write");
        let ok_file = dir.join("probe-ok.txt");
        let mut err = Vec::new();
        let code = run(
            &ProbeAction::Write {
                path: ok_file.to_string_lossy().into_owned(),
            },
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(fs::read_to_string(&ok_file).unwrap(), "ok");
        assert_eq!(err, b"");

        let bad_file = dir.join("nonexistent-subdir").join("denied.txt");
        let code = run(
            &ProbeAction::Write {
                path: bad_file.to_string_lossy().into_owned(),
            },
            &mut err,
        );
        assert_eq!(code, ExitCode::FAILURE);
        assert_ne!(err, b"");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_connect_succeeds_against_open_listener_and_fails_against_closed_port() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_thread = std::thread::spawn(move || {
            let _ = listener.accept();
        });

        let mut err = Vec::new();
        let code = run(
            &ProbeAction::Connect {
                host: "127.0.0.1".to_owned(),
                port,
                timeout_ms: 2_000,
            },
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(err, b"");
        let _ = accept_thread.join();

        // Bind and immediately drop a listener to get a closed ephemeral port.
        let closed_port = {
            let tmp = TcpListener::bind("127.0.0.1:0").unwrap();
            tmp.local_addr().unwrap().port()
        };
        let code = run(
            &ProbeAction::Connect {
                host: "127.0.0.1".to_owned(),
                port: closed_port,
                timeout_ms: 500,
            },
            &mut err,
        );
        assert_ne!(code, ExitCode::SUCCESS);
        assert_ne!(err, b"");
    }
}
