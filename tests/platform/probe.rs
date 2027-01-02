//! Exercise the production launcher while its process tree is still alive.
use super::{Launch, Policy, Role, Sandbox, Service, Startup, services::Group};
use std::{fs, io, path::Path, time::Duration};
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::test]
#[ignore = "requires cargo build --example native-peer and native confinement"]
async fn confined_process_tree() -> io::Result<()> {
    assert!(
        std::env::var_os("CADRE_TEST_AMBIENT").is_some(),
        "set a parent-only environment marker"
    );
    let dir = tempfile::tempdir_in(".")?;
    let root = dir.path().canonicalize()?;
    let name = format!("native-peer{}", std::env::consts::EXE_SUFFIX);
    let peer = root.join(&name);
    fs::copy(Path::new("../target/debug/examples").join(name), &peer)?;
    let input = root.join("input");
    fs::write(&input, "input")?;
    let work = root.join("work");
    fs::create_dir(&work)?;
    let sandbox = Sandbox::new(Policy {
        root: work,
        tool: Some(peer),
        inputs: [("source".into(), input.clone())].into(),
        environment: [("CADRE_TEST_TOOL".into(), "tool only".into())].into(),
        services: [(
            "oracle".into(),
            Service {
                program: "/tool".into(),
                args: vec!["serve".into()],
            },
        )]
        .into(),
        ..Default::default()
    })?;
    let mut launch = Launch::new("/tool", ["probe"]);
    launch.scratch = true;
    launch.inputs.push("source".into());
    launch.services.push("oracle".into());
    let effective = sandbox.resolve(&launch)?;
    let mut group = Group::new(&effective, None);
    group.start(&sandbox, &effective).await.unwrap();
    let Startup::Running(mut process) = sandbox
        .spawn(launch, &effective, Role::Command, &mut group)
        .await?
    else {
        panic!("probe interrupted before launch");
    };
    let mut replies = BufReader::new(process.child.stdout.take().unwrap()).lines();
    let mut pids = [0u32; 2];
    for pid in &mut pids {
        let line = tokio::time::timeout(Duration::from_secs(10), replies.next_line()).await??;
        *pid = line
            .expect("probe exited without replying")
            .parse()
            .unwrap();
        assert!(*pid > 0);
    }
    assert_ne!(pids[0], pids[1]);
    assert_eq!(fs::read(input)?, b"input");
    #[cfg(not(target_os = "linux"))]
    {
        assert_eq!(pids[0], process.pid);
        for output in ["probe", "descendant"] {
            assert_eq!(fs::read(process.cwd.join(output))?, b"ok");
        }
    }
    #[cfg(windows)]
    process.guard.check_kill_on_close(pids)?;
    #[cfg(unix)]
    {
        #[cfg(target_os = "macos")]
        {
            use rustix::process::{Pid, getpgid, getpgrp};
            let [parent, descendant] = pids.map(|pid| Pid::from_raw(pid as i32));
            let pgid = getpgid(parent)?;
            assert_ne!(pgid, getpgrp());
            assert_eq!(pgid, getpgid(descendant)?);
        }
        let code = process.reap().await?;
        // Bubblewrap can report its namespace's SIGKILL as 128 + 9.
        assert!(code.is_none() || (cfg!(target_os = "linux") && code == Some(137)));
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(5), replies.next_line())
            .await??
            .is_none()
    );
    assert_eq!(group.finish().await, None);
    Ok(())
}
