//! Blocking `std::thread` TCP↔Unix half-open bridge and loopback listener
//! FD handoff for Linux `bwrap` isolated network namespaces.
//!
//! Zero async runtime, zero `serde_json` — uses only `std` + minimal `libc` on Unix.

use std::io::Write;
use std::process::ExitCode;

/// Relay operation executed by `cadre-helper relay`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayAction {
    /// Bridge local TCP ports inside a `bwrap` network namespace over mounted
    /// host Unix domain sockets (`p<port>.sock`), then spawn `command`.
    Forward {
        socket_dir: String,
        ports: Vec<u16>,
        command: String,
        args: Vec<String>,
    },
    /// Bind ephemeral `127.0.0.1:0` listeners, pass them as inherited blocking
    /// FDs `3..3+N` with `LISTEN_FDS`/`LISTEN_FDNAMES`/`CADRE_LOOPBACK_PORTS`,
    /// and exec `command`.
    Listen {
        names: Vec<String>,
        command: String,
        args: Vec<String>,
    },
}

/// Validate a loopback listener name (`^[A-Za-z][A-Za-z0-9_.-]{0,63}$`).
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

/// Format a minimal JSON object mapping listener names to ports without `serde_json`.
#[cfg_attr(not(any(unix, test)), allow(dead_code))]
pub fn format_ports_json(entries: &[(&str, u16)]) -> String {
    let mut out = String::from("{");
    for (idx, (name, port)) in entries.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        push_json_string(&mut out, name);
        out.push(':');
        out.push_str(&port.to_string());
    }
    out.push('}');
    out
}

#[cfg_attr(not(any(unix, test)), allow(dead_code))]
fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\x08' => out.push_str("\\b"),
            '\x0C' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let code = (c as u32) as usize;
                out.push_str("\\u00");
                out.push(HEX[(code >> 4) & 0xF] as char);
                out.push(HEX[code & 0xF] as char);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Run a `cadre-helper relay` action.
pub fn run(action: &RelayAction, stderr: &mut dyn Write) -> ExitCode {
    #[cfg(unix)]
    {
        unix_impl::run(action, stderr)
    }
    #[cfg(not(unix))]
    {
        let _ = action;
        let _ = writeln!(
            stderr,
            "cadre-helper relay is only supported on Unix platforms"
        );
        ExitCode::from(125)
    }
}

#[cfg(unix)]
mod unix_impl {
    use super::{RelayAction, format_ports_json};
    use std::io::{self, Read, Write};
    use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpListener, TcpStream};
    use std::os::fd::{IntoRawFd, RawFd};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::Path;
    use std::process::{Command, ExitCode};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::thread::{self, JoinHandle};

    static ACTIVE_CHILD_PID: AtomicI32 = AtomicI32::new(0);

    extern "C" fn forward_signal_handler(sig: libc::c_int) {
        let pid = ACTIVE_CHILD_PID.load(Ordering::SeqCst);
        if pid > 0 {
            // SAFETY: `libc::kill` is async-signal-safe per POSIX.
            unsafe {
                libc::kill(pid, sig);
            }
        }
    }

    fn install_signal_forwarders() {
        // SAFETY: `forward_signal_handler` only performs an atomic load and `libc::kill`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = forward_signal_handler as *const () as usize;
            libc::sigemptyset(&raw mut sa.sa_mask);
            sa.sa_flags = libc::SA_RESTART;
            libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
        }
    }

    /// Running set of blocking TCP->Unix bridges with RAII shutdown.
    pub struct TcpToUnixBridgeSet {
        pub bound_ports: Vec<(u16, u16)>,
        stop: Arc<AtomicBool>,
        threads: Vec<JoinHandle<()>>,
    }

    impl TcpToUnixBridgeSet {
        pub fn start(socket_dir: &Path, ports: &[u16], ephemeral_listen: bool) -> io::Result<Self> {
            let stop = Arc::new(AtomicBool::new(false));
            let mut bound_ports = Vec::with_capacity(ports.len());
            let mut listeners = Vec::with_capacity(ports.len());

            for &port in ports {
                let bind_port = if ephemeral_listen { 0 } else { port };
                let listener =
                    TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, bind_port))?;
                let actual_port = listener.local_addr()?.port();
                bound_ports.push((port, actual_port));
                let sock_path = socket_dir.join(format!("p{port}.sock"));
                listeners.push((listener, sock_path));
            }

            let mut threads = Vec::with_capacity(listeners.len());
            for (listener, sock_path) in listeners {
                let stop_flag = Arc::clone(&stop);
                let handle = thread::spawn(move || {
                    accept_loop(&listener, &sock_path, &stop_flag);
                });
                threads.push(handle);
            }

            Ok(Self {
                bound_ports,
                stop,
                threads,
            })
        }

        pub fn shutdown(&mut self) {
            if self.stop.swap(true, Ordering::SeqCst) {
                return;
            }
            // Wake each blocking accept() by opening a short loopback connection.
            for &(_, actual_port) in &self.bound_ports {
                let _ = TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, actual_port));
            }
            for handle in self.threads.drain(..) {
                let _ = handle.join();
            }
        }
    }

    impl Drop for TcpToUnixBridgeSet {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    fn accept_loop(listener: &TcpListener, sock_path: &Path, stop: &Arc<AtomicBool>) {
        loop {
            match listener.accept() {
                Ok((tcp, _)) => {
                    if stop.load(Ordering::SeqCst) {
                        drop(tcp);
                        break;
                    }
                    let target = sock_path.to_path_buf();
                    thread::spawn(move || {
                        bridge_tcp_to_unix(&tcp, &target);
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    fn copy_half<R: Read, W: Write>(reader: &mut R, writer: &mut W) {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if writer.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    fn bridge_tcp_to_unix(tcp: &TcpStream, sock_path: &Path) {
        let Ok(unix) = UnixStream::connect(sock_path) else {
            let _ = tcp.shutdown(Shutdown::Both);
            return;
        };
        let (Ok(mut tcp_read), Ok(mut tcp_write)) = (tcp.try_clone(), tcp.try_clone()) else {
            return;
        };
        let (Ok(mut unix_read), Ok(mut unix_write)) = (unix.try_clone(), unix.try_clone()) else {
            return;
        };

        let t1 = thread::spawn(move || {
            copy_half(&mut tcp_read, &mut unix_write);
            let _ = unix_write.shutdown(Shutdown::Write);
        });
        copy_half(&mut unix_read, &mut tcp_write);
        let _ = tcp_write.shutdown(Shutdown::Write);
        let _ = t1.join();
    }

    pub fn run(action: &RelayAction, stderr: &mut dyn Write) -> ExitCode {
        match action {
            RelayAction::Forward {
                socket_dir,
                ports,
                command,
                args,
            } => run_forward(Path::new(socket_dir), ports, command, args, stderr),
            RelayAction::Listen {
                names,
                command,
                args,
            } => run_listen(names, command, args, stderr),
        }
    }

    fn run_forward(
        socket_dir: &Path,
        ports: &[u16],
        command: &str,
        args: &[String],
        stderr: &mut dyn Write,
    ) -> ExitCode {
        let mut bridges = match TcpToUnixBridgeSet::start(socket_dir, ports, false) {
            Ok(b) => b,
            Err(err) => {
                let _ = writeln!(stderr, "cadre-helper relay forward failed: {err}");
                return ExitCode::from(125);
            }
        };

        let mut child = match Command::new(command).args(args).spawn() {
            Ok(c) => c,
            Err(err) => {
                bridges.shutdown();
                let _ = writeln!(stderr, "failed to spawn `{command}`: {err}");
                return ExitCode::from(127);
            }
        };

        let child_pid = i32::try_from(child.id()).unwrap_or(0);
        ACTIVE_CHILD_PID.store(child_pid, Ordering::SeqCst);
        install_signal_forwarders();

        let status = child.wait();
        ACTIVE_CHILD_PID.store(0, Ordering::SeqCst);
        bridges.shutdown();

        match status {
            Ok(status) => {
                if let Some(code) = status.code() {
                    ExitCode::from(u8::try_from(code).unwrap_or(1))
                } else if let Some(sig) = status.signal() {
                    let code = 128i32.saturating_add(sig);
                    ExitCode::from(u8::try_from(code).unwrap_or(1))
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                let _ = writeln!(stderr, "failed to wait for `{command}`: {err}");
                ExitCode::from(125)
            }
        }
    }

    fn remap_fds_to_listen_slots(raw_fds: &[RawFd]) -> io::Result<()> {
        if raw_fds.is_empty() {
            return Ok(());
        }
        let count = i32::try_from(raw_fds.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many listener FDs"))?;
        let min_temp_fd = 3i32
            .checked_add(count)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "too many listener FDs"))?;
        let mut staged = Vec::with_capacity(raw_fds.len());

        // 1. Stage every source FD >= 3 + count with CLOEXEC so original FDs and
        //    target slots `3..3+N` cannot collide.
        for &src in raw_fds {
            // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` duplicates a valid open FD.
            let dup = unsafe { libc::fcntl(src, libc::F_DUPFD_CLOEXEC, min_temp_fd) };
            if dup < 0 {
                let err = io::Error::last_os_error();
                for fd in staged {
                    unsafe {
                        libc::close(fd);
                    }
                }
                for &orig in raw_fds {
                    unsafe {
                        libc::close(orig);
                    }
                }
                return Err(err);
            }
            staged.push(dup);
        }

        // 2. Close all original FDs before populating `3..3+N`. Every staged FD was
        //    allocated while `raw_fds` were open, so they are guaranteed disjoint.
        for &orig in raw_fds {
            // SAFETY: `orig` was surrendered via `IntoRawFd` and already staged.
            unsafe {
                libc::close(orig);
            }
        }

        // 3. Map each staged descriptor onto slot `3 + idx`, clearing CLOEXEC.
        for (idx, &src) in staged.iter().enumerate() {
            let target = 3 + i32::try_from(idx).unwrap_or(0);
            // SAFETY: `src >= 3 + count > target`, so `dup2` always duplicates and clears CLOEXEC.
            let rc = unsafe { libc::dup2(src, target) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                for fd in staged {
                    unsafe {
                        libc::close(fd);
                    }
                }
                for prev in 0..idx {
                    let prev_target = 3 + i32::try_from(prev).unwrap_or(0);
                    unsafe {
                        libc::close(prev_target);
                    }
                }
                return Err(err);
            }
        }

        // 4. Close temporary staged descriptors so only `3..3+N` remain open across exec.
        for fd in staged {
            // SAFETY: `fd` is our temporary duplicated descriptor.
            unsafe {
                libc::close(fd);
            }
        }
        Ok(())
    }

    fn run_listen(
        names: &[String],
        command: &str,
        args: &[String],
        stderr: &mut dyn Write,
    ) -> ExitCode {
        let mut listeners = Vec::with_capacity(names.len());
        let mut port_pairs: Vec<(&str, u16)> = Vec::with_capacity(names.len());

        for name in names {
            let listener = match TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)) {
                Ok(l) => l,
                Err(err) => {
                    let _ = writeln!(stderr, "failed to bind loopback listener `{name}`: {err}");
                    return ExitCode::from(125);
                }
            };
            if let Err(err) = listener.set_nonblocking(false) {
                let _ = writeln!(stderr, "failed to set blocking mode on `{name}`: {err}");
                return ExitCode::from(125);
            }
            let port = match listener.local_addr() {
                Ok(addr) => addr.port(),
                Err(err) => {
                    let _ = writeln!(stderr, "failed to inspect listener address `{name}`: {err}");
                    return ExitCode::from(125);
                }
            };
            port_pairs.push((name.as_str(), port));
            listeners.push(listener);
        }

        // Transfer ownership of raw FDs BEFORE remapping so `TcpListener::drop` cannot
        // close remapped slots `3..3+N` when `bind()` allocated FDs starting at 3.
        let raw_fds: Vec<RawFd> = listeners.into_iter().map(IntoRawFd::into_raw_fd).collect();
        if let Err(err) = remap_fds_to_listen_slots(&raw_fds) {
            let _ = writeln!(stderr, "failed to remap loopback listener FDs: {err}");
            return ExitCode::from(125);
        }

        let ports_json = format_ports_json(&port_pairs);
        let listen_fds = names.len().to_string();
        let listen_fdnames = names.join(":");
        // SAFETY: `run_listen` is single-threaded and immediately calls `exec()`.
        unsafe {
            set_env_cstr(c"LISTEN_FDS", &listen_fds);
            set_env_cstr(c"LISTEN_FDNAMES", &listen_fdnames);
            set_env_cstr(c"CADRE_LOOPBACK_PORTS", &ports_json);
        }
        let err = Command::new(command).args(args).exec();
        let _ = writeln!(stderr, "failed to exec `{command}`: {err}");
        ExitCode::from(127)
    }

    unsafe fn set_env_cstr(key: &std::ffi::CStr, value: &str) {
        if let Ok(val) = std::ffi::CString::new(value) {
            unsafe {
                libc::setenv(key.as_ptr(), val.as_ptr(), 1);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;
        use std::time::{SystemTime, UNIX_EPOCH};

        fn short_temp_dir(prefix: &str) -> PathBuf {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = PathBuf::from(format!(
                "/tmp/{prefix}-{}-{}",
                std::process::id(),
                nanos % 1_000_000
            ));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        #[test]
        fn tcp_to_unix_half_open_bridge_roundtrips_and_propagates_eof() {
            let dir = short_temp_dir("cr");
            let sock_path = dir.join("p4000.sock");
            let unix_listener = UnixListener::bind(&sock_path).unwrap();

            // Server reads until client half-closes (Shutdown::Write), then replies and closes.
            let server_thread = thread::spawn(move || {
                let (mut stream, _) = unix_listener.accept().unwrap();
                let mut received = Vec::new();
                stream.read_to_end(&mut received).unwrap();
                let mut reply = b"echo:".to_vec();
                reply.extend_from_slice(&received);
                stream.write_all(&reply).unwrap();
                let _ = stream.shutdown(Shutdown::Write);
            });

            let mut bridges = TcpToUnixBridgeSet::start(&dir, &[4000], true).unwrap();
            let bound_port = bridges
                .bound_ports
                .iter()
                .find(|(p, _)| *p == 4000)
                .unwrap()
                .1;

            let mut client = TcpStream::connect(("127.0.0.1", bound_port)).unwrap();
            client.write_all(b"hello-half-open").unwrap();
            client.shutdown(Shutdown::Write).unwrap();

            let mut response = Vec::new();
            client.read_to_end(&mut response).unwrap();
            assert_eq!(response, b"echo:hello-half-open");

            server_thread.join().unwrap();
            bridges.shutdown();
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn tcp_to_unix_bridge_handles_concurrent_connections() {
            let dir = short_temp_dir("crc");
            let sock_path = dir.join("p5000.sock");
            let unix_listener = UnixListener::bind(&sock_path).unwrap();

            let server_thread = thread::spawn(move || {
                for _ in 0..4 {
                    let (mut stream, _) = unix_listener.accept().unwrap();
                    thread::spawn(move || {
                        let mut data = Vec::new();
                        stream.read_to_end(&mut data).unwrap();
                        stream.write_all(&data).unwrap();
                    });
                }
            });

            let mut bridges = TcpToUnixBridgeSet::start(&dir, &[5000], true).unwrap();
            let bound_port = bridges
                .bound_ports
                .iter()
                .find(|(p, _)| *p == 5000)
                .unwrap()
                .1;

            let mut clients = Vec::new();
            for i in 0..4 {
                clients.push(thread::spawn(move || {
                    let mut c = TcpStream::connect(("127.0.0.1", bound_port)).unwrap();
                    let payload = format!("msg-{i}");
                    c.write_all(payload.as_bytes()).unwrap();
                    c.shutdown(Shutdown::Write).unwrap();
                    let mut out = String::new();
                    c.read_to_string(&mut out).unwrap();
                    assert_eq!(out, payload);
                }));
            }
            for handle in clients {
                handle.join().unwrap();
            }

            server_thread.join().unwrap();
            bridges.shutdown();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_listener_names() {
        assert!(is_valid_listener_name("mcp"));
        assert!(is_valid_listener_name("A_1.2-3"));
        assert!(!is_valid_listener_name(""));
        assert!(!is_valid_listener_name("1abc"));
        assert!(!is_valid_listener_name("bad/name"));
        assert!(!is_valid_listener_name(&"a".repeat(65)));
    }

    #[test]
    fn formats_ports_json_with_proper_escaping() {
        assert_eq!(format_ports_json(&[]), "{}");
        assert_eq!(
            format_ports_json(&[("mcp", 50001), ("health", 50002)]),
            r#"{"mcp":50001,"health":50002}"#
        );
    }
}
