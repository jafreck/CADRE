//! Test-only standalone tool, ACP peer and offline service. Never packaged.
use serde_json::{Value, json};
use socket2::{Domain, SockAddr, Socket, Type};
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::{env, fs, thread, time::Duration};

fn path(key: &str) -> PathBuf {
    env::var_os(key).unwrap().into()
}

fn agent() {
    let mut lines = io::stdin().lock().lines();
    for (id, method) in [(1, "initialize"), (2, "session/new"), (3, "session/prompt")] {
        let request: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(request["method"], method);
        let result = match id {
            1 => json!({"protocolVersion":1,"agentCapabilities":{"cadreFinalMessage":true}}),
            2 => {
                assert_eq!(request["params"]["cwd"], json!(path("CADRE_WORK")));
                json!({"sessionId":"native"})
            }
            _ => {
                println!(
                    "{}",
                    json!({"jsonrpc":"2.0","method":"session/update","params":{
                    "sessionId":"native","update":{"sessionUpdate":"agent_message_chunk",
                    "messageId":"final","content":{"type":"text","text":"complete"}}}})
                );
                json!({"stopReason":"end_turn","usage":{"totalTokens":7}})
            }
        };
        println!("{}", json!({"jsonrpc":"2.0","id":id,"result":result}));
    }
}

fn oracle(server: bool) -> io::Result<()> {
    let address = SockAddr::unix(path("CADRE_SERVICE_oracle"))?;
    let mut socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    if server {
        socket.bind(&address)?;
        socket.listen(1)?;
        println!("READY");
        loop {
            let (mut client, _) = socket.accept()?;
            client.write_all(b"oracle")?;
        }
    } else {
        socket
            .connect(&address)
            .expect("connect to the selected oracle");
        #[cfg(windows)]
        assert_eq!(
            fs::write(
                path("CADRE_SERVICE_oracle").with_file_name("unexpected"),
                "bad"
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        let mut answer = [0; 6];
        socket.read_exact(&mut answer)?;
        assert_eq!(&answer, b"oracle");
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let cwd = env::current_dir().expect("read process working directory");
    let work = path("CADRE_WORK");
    // AppContainer grants the staged directory, not metadata access to its
    // host ancestors. Both paths are already absolute local paths on Windows.
    #[cfg(windows)]
    assert_eq!(cwd, work);
    #[cfg(unix)]
    assert_eq!(cwd.canonicalize()?, work.canonicalize()?);
    assert!(env::var_os("CADRE_TEST_AMBIENT").is_none());
    let mode = env::args().nth(1).unwrap();
    if matches!(mode.as_str(), "probe" | "descendant") {
        #[cfg(windows)]
        {
            use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
            use windows_sys::Win32::{
                Security::{GetTokenInformation, TOKEN_QUERY, TokenIsAppContainer},
                System::Threading::{GetCurrentProcess, OpenProcessToken},
            };
            let mut token = std::ptr::null_mut();
            let mut isolated = 0u32;
            let mut size = 0;
            // SAFETY: own the token until the query fills the live DWORD buffers.
            unsafe {
                assert_ne!(
                    OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token),
                    0
                );
                let token = OwnedHandle::from_raw_handle(token);
                assert_ne!(
                    GetTokenInformation(
                        token.as_raw_handle(),
                        TokenIsAppContainer,
                        (&raw mut isolated).cast(),
                        size_of_val(&isolated) as u32,
                        &mut size
                    ),
                    0
                );
            }
            assert_ne!(isolated, 0);
            for key in ["SYSTEMROOT", "LOCALAPPDATA", "TEMP"] {
                assert!(path(key).is_absolute());
            }
        }
        let input = path("CADRE_INPUTS").join("source");
        assert_eq!(fs::read(&input)?, b"input");
        let denied = fs::OpenOptions::new().write(true).open(&input).unwrap_err();
        assert!(
            denied.kind() == io::ErrorKind::PermissionDenied
                || (cfg!(target_os = "linux")
                    && denied.kind() == io::ErrorKind::ReadOnlyFilesystem)
        );
        fs::write(&mode, "ok")?;
        oracle(false)?;
        println!("{}", std::process::id());
        io::stdout().flush()?;
        if mode == "probe" {
            std::process::Command::new(env::current_exe()?)
                .arg("descendant")
                .spawn()?
                .wait()?;
        } else {
            thread::sleep(Duration::from_secs(30));
        }
        return Err(io::Error::other("process tree survived teardown"));
    }
    if mode == "check" {
        assert!(env::var_os("CADRE_TEST_TOOL").is_none());
        let first = env::split_paths(&env::var_os("PATH").unwrap())
            .next()
            .unwrap();
        assert_eq!(first, path("CADRE_TOOLS").join("compiler/bin"));
    } else {
        assert_eq!(env::var("CADRE_TEST_TOOL").unwrap(), "tool only");
        assert!(!path("CADRE_INPUTS").join("source").exists());
        assert!(!path("CADRE_TOOLS").join("compiler").exists());
    }
    assert_eq!(
        env::var_os("CADRE_SERVICE_oracle").is_some(),
        matches!(mode.as_str(), "serve" | "check")
    );
    match mode.as_str() {
        "agent" => agent(),
        "serve" => oracle(true)?,
        "check" => {
            oracle(false)?;
            let source = path("CADRE_INPUTS").join("source");
            assert_eq!(fs::read(&source)?, b"input");
            assert!(fs::write(&source, "bad").is_err());
            assert!(fs::write(path("CADRE_CANDIDATE").join("value"), "bad").is_err());
            fs::write("artifact", "ok")?;
            io::stdout().write_all(&[42; 70000])?;
            io::stderr().write_all(b"\0end")?;
        }
        "evidence" => {
            let log = path("CADRE_EVIDENCE").join("build");
            assert_eq!(fs::read(log.join("stdout"))?, vec![42; 70000]);
            assert_eq!(fs::read(log.join("stderr"))?, b"\0end");
            assert!(fs::write(log.join("stdout"), "bad").is_err());
        }
        "edit" => {
            assert_eq!(fs::read("value")?, b"initial");
            assert!(fs::OpenOptions::new().append(true).open(".git").is_err());
            fs::write("value", "changed")?;
        }
        "read" => {
            assert_eq!(
                fs::read("value").expect("read staged checkout value"),
                b"initial"
            );
            assert!(fs::write("value", "bad").is_err());
        }
        "sleep" => thread::sleep(Duration::from_secs(30)),
        "tree" => {
            let mut child = std::process::Command::new(env::current_exe()?)
                .arg("sleep")
                .spawn()?;
            println!("{}", child.id());
            child.wait()?;
        }
        _ => panic!("unexpected mode"),
    }
    Ok(())
}
