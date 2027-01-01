use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use cadre_sandbox::{
    DockerConfig, DriverKind, EnvPolicy, ExecRequest, FsPolicy, NetworkMode, Sandbox,
    SandboxConfig, SandboxMode, TimeoutPolicy, canonicalize_existing, remove_tree_force,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let raw =
            std::env::temp_dir().join(format!("cadre-docker-{name}-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&raw).expect("create temp dir");
        let path = canonicalize_existing(&raw).expect("canonicalize temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = remove_tree_force(&self.path);
    }
}

fn docker_e2e_enabled() -> bool {
    std::env::var("CADRE_E2E_DOCKER").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn docker_image() -> String {
    std::env::var("CADRE_E2E_DOCKER_IMAGE").unwrap_or_else(|_| "alpine:3.20".to_string())
}

#[tokio::test]
async fn docker_verify_and_exec_online_and_none() {
    if !docker_e2e_enabled() {
        eprintln!("skipping docker_e2e test (set CADRE_E2E_DOCKER=1 to run)");
        return;
    }

    let base = TempDir::new("verify");
    let sandbox = Sandbox::new(SandboxConfig {
        mode: SandboxMode::Docker(DockerConfig {
            image: docker_image(),
            docker_bin: None,
            user: None,
            extra_args: vec![],
            pull: false,
        }),
        scratch_base_dir: base.path.join("scratch"),
        ..SandboxConfig::default()
    })
    .expect("create docker sandbox");

    assert_eq!(sandbox.driver(), DriverKind::Docker);

    let verify = sandbox.verify().await.expect("docker verify");
    assert!(verify.confined);
    assert!(verify.shell_available);
    assert!(verify.passed, "docker verify failed: {verify:?}");

    // NetworkMode::None should have only loopback (no default route / eth0).
    let net_none = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                "ip route 2>/dev/null || cat /proc/net/route".to_string(),
            ],
            network: Some(NetworkMode::None),
            ..ExecRequest::new("")
        })
        .await
        .expect("docker exec network none");
    assert_eq!(net_none.exit_code, Some(0));
    assert!(!net_none.stdout.contains("default via"));

    // NetworkMode::Online should have bridge networking configured.
    let net_online = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec!["-c".to_string(), "ip route".to_string()],
            network: Some(NetworkMode::Online),
            ..ExecRequest::new("")
        })
        .await
        .expect("docker exec network online");
    assert_eq!(net_online.exit_code, Some(0));
    assert!(
        net_online.stdout.contains("default via"),
        "expected bridge default route: {}",
        net_online.stdout
    );
}

#[tokio::test]
async fn docker_bind_mounts_deny_write_and_env_forwarding() {
    if !docker_e2e_enabled() {
        eprintln!("skipping docker_e2e test (set CADRE_E2E_DOCKER=1 to run)");
        return;
    }

    let base = TempDir::new("mounts");
    let workspace = base.path.join("workspace");
    let locked = workspace.join("locked");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("keep.txt"), "original").unwrap();

    let sandbox = Sandbox::new(SandboxConfig {
        mode: SandboxMode::Docker(DockerConfig {
            image: docker_image(),
            docker_bin: None,
            user: None,
            extra_args: vec![],
            pull: false,
        }),
        fs_policy: FsPolicy {
            read_roots: vec![],
            write_roots: vec![workspace.clone()],
            deny_write_roots: vec![locked.clone()],
        },
        env: EnvPolicy::Clean {
            pass_through: vec![],
            set: BTreeMap::from([("SECRET_TOKEN".to_string(), "docker-env-val".to_string())]),
        },
        scratch_base_dir: base.path.join("scratch"),
        ..SandboxConfig::default()
    })
    .expect("create docker sandbox");

    let writable_file = workspace.join("created.txt");
    let locked_file = locked.join("bad.txt");

    let out = sandbox
        .exec(ExecRequest {
            command: "/bin/sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!(
                    "printf '%s' \"$SECRET_TOKEN\" > '{}' && ! (printf 'bad' > '{}' 2>/dev/null)",
                    writable_file.display(),
                    locked_file.display()
                ),
            ],
            network: Some(NetworkMode::None),
            ..ExecRequest::new("")
        })
        .await
        .expect("docker mount test");

    assert_eq!(out.exit_code, Some(0), "stderr={}", out.stderr);
    assert_eq!(
        fs::read_to_string(&writable_file).unwrap(),
        "docker-env-val"
    );
    assert!(!locked_file.exists());
}

#[tokio::test]
async fn docker_cancel_stops_and_removes_container() {
    if !docker_e2e_enabled() {
        eprintln!("skipping docker_e2e test (set CADRE_E2E_DOCKER=1 to run)");
        return;
    }

    let base = TempDir::new("cancel");
    let sandbox = Sandbox::new(SandboxConfig {
        mode: SandboxMode::Docker(DockerConfig {
            image: docker_image(),
            docker_bin: None,
            user: None,
            extra_args: vec![],
            pull: false,
        }),
        scratch_base_dir: base.path.join("scratch"),
        ..SandboxConfig::default()
    })
    .expect("create docker sandbox");

    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        trigger.cancel();
    });

    let start = Instant::now();
    let out = sandbox
        .exec_with_cancel(
            ExecRequest {
                command: "/bin/sh".to_string(),
                args: vec!["-c".to_string(), "sleep 60".to_string()],
                network: Some(NetworkMode::None),
                timeouts: Some(TimeoutPolicy {
                    kill_grace_ms: 500,
                    ..TimeoutPolicy::default()
                }),
                ..ExecRequest::new("")
            },
            cancel,
        )
        .await
        .expect("docker cancel exec");

    assert!(out.cancelled);
    assert!(start.elapsed() < Duration::from_secs(10));
}
