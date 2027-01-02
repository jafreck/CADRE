use cadre::{Agent, Error, Graph, Launch, Result, Session};

fn expect_code<T>(result: Result<T>, expected: &str) {
    match result {
        Err(Error::Runtime { code, .. }) => assert_eq!(code, expected),
        Err(error) => panic!("expected {expected}, got {error}"),
        Ok(_) => panic!("expected {expected}"),
    }
}

#[tokio::test]
async fn host_sessions_never_fall_back_to_unconfined_execution() -> Result<()> {
    let session = Session::open().await?;
    let launch = Launch::new("/usr/bin/echo", ["not authorized"]);
    expect_code(session.exec(launch.clone()).await, "NOT_AUTHORIZED");
    expect_code(session.verify().await, "NOT_AUTHORIZED");
    expect_code(
        session.workspace().private_checkout("HEAD", true).await,
        "NOT_AUTHORIZED",
    );

    let mut graph = Graph::new();
    graph.agent_task("agent", launch.clone(), Agent::default());
    expect_code(
        session.start(&graph).await?.result().await,
        "NOT_AUTHORIZED",
    );

    // A retained context must never silently become a session-level grant.
    let retired = session.run_slot(|ctx| async move { Ok(ctx) }).await?;
    expect_code(retired.exec(launch.clone()).await, "STALE_INVOCATION");
    expect_code(
        retired.agent(launch, Agent::default()).await,
        "STALE_INVOCATION",
    );
    expect_code(retired.check([]).await, "STALE_INVOCATION");
    expect_code(
        retired.workspace().private_checkout("HEAD", false).await,
        "STALE_INVOCATION",
    );
    session.close().await
}

#[cfg(any(target_os = "macos", windows))]
#[tokio::test]
async fn native_policy_is_enforced_by_the_embedded_runtime() -> Result<()> {
    let root = std::env::current_dir()?.join(format!(".cadre-native-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let session = Session::builder()
        .policy(cadre::Policy {
            root: root.clone(),
            ..Default::default()
        })
        .open()
        .await?;
    let proof = session.verify().await?.proof.unwrap();
    assert!(proof.network_denied && proof.protected_write_denied && !proof.workspace_writable);
    #[cfg(windows)]
    let mut command = Launch::new(
        &format!(r"{}\System32\cmd.exe", std::env::var("SystemRoot").unwrap()),
        ["/D", "/C", "echo native"],
    );
    #[cfg(target_os = "macos")]
    let mut command = Launch::new("/bin/echo", ["native"]);
    let execution = session.exec(command.clone()).await?;
    assert_eq!(String::from_utf8_lossy(&execution.stdout).trim(), "native");
    command.writable = Some(true);
    expect_code(session.exec(command).await, "EXECUTION_FAILED");
    session.close().await?;
    std::fs::remove_dir(root)?;
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use cadre::{CheckGroup, OutputRequest, Policy, PolicyCheck, RetryPolicy, Schema, Status};
    use std::{fs, path::PathBuf, process::Command};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let path = std::env::current_dir()
                .unwrap()
                .join(format!(".cadre-{name}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn policy(&self) -> Policy {
            let root = self.0.join("work");
            fs::create_dir(&root).unwrap();
            Policy {
                root,
                ..Default::default()
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn advisory_checks_do_not_drive_repairs_and_each_attempt_gets_one_group() -> Result<()> {
        let fixture = Fixture::new("checks");
        let session = Session::builder().policy(fixture.policy()).open().await?;
        let mut graph = Graph::new();
        let body = graph.task("review", |ctx| async move {
            let iteration = ctx.attempt().iteration;
            let report = ctx
                .check(CheckGroup {
                    policies: vec![
                        PolicyCheck {
                            name: "format".into(),
                            failure: Some("style".into()),
                        },
                        PolicyCheck {
                            name: "contract".into(),
                            failure: (iteration == 1).then(|| "missing".into()),
                        },
                    ],
                    advisory: vec![0],
                    ..Default::default()
                })
                .await?;
            assert_eq!(report.advisories[0].reason, "style");
            expect_code(ctx.check([]).await, "DUPLICATE_CHECK");
            Ok(iteration)
        });
        graph.verify(body, "repair", 2, |ctx| async move {
            assert_eq!(ctx.failures().len(), 1);
            assert_eq!(ctx.failures()[0].policy.as_deref(), Some("contract"));
            Ok(())
        });
        let outputs = session.start(&graph).await?.result().await?;
        assert_eq!(*outputs.output(body)?, 2);
        session.close().await
    }

    #[tokio::test]
    async fn leased_checks_pin_the_revision_and_release_outlives_the_invocation() -> Result<()> {
        let fixture = Fixture::new("workspace");
        let repo = fixture.0.join("repo");
        fs::create_dir(&repo)?;
        let git = |args: &[&str]| {
            let output = Command::new("/usr/bin/git")
                .env_clear()
                .current_dir(&repo)
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        git(&["commit", "--allow-empty", "-m", "base"]);
        let head = git(&["rev-parse", "HEAD"]);
        let policy = Policy {
            writable: true,
            ..fixture.policy()
        };
        let session = Session::builder()
            .policy(policy)
            .repository(repo)
            .open()
            .await?;
        let checkout = session
            .workspace()
            .checkout("review", "main", &head, None)
            .await?;
        let lease = session.use_lease(&checkout);
        assert_eq!(lease.inspect().await?.head, head);
        expect_code(lease.commit("stale", "wrong").await, "WORKSPACE_FAILED");
        lease.release().await?;
        expect_code(lease.inspect().await, "WORKSPACE_FAILED");
        session.workspace().prune("review", &head).await?;

        let retained = session
            .run_slot(|ctx| async move {
                let info = ctx.workspace().private_checkout("main", false).await?;
                let report = ctx
                    .use_lease(&info)
                    .check(CheckGroup {
                        policies: vec![PolicyCheck {
                            name: "review".into(),
                            failure: None,
                        }],
                        ..Default::default()
                    })
                    .await?;
                assert_eq!(report.revision.as_ref(), Some(&info.head));
                Ok((ctx, info))
            })
            .await?;
        let lease = retained.0.use_lease(&retained.1);
        expect_code(lease.diff().await, "STALE_INVOCATION");
        assert_eq!(lease.release().await?.head, head);
        session.close().await
    }

    async fn confined_session(fixture: &Fixture) -> Result<Session> {
        Session::builder()
            .policy(Policy {
                tool: Some(fs::canonicalize("../tests/fixtures/acp_peer.py")?),
                ..fixture.policy()
            })
            .open()
            .await
    }

    fn role(prompt: &str) -> Agent {
        Agent {
            prompt: prompt.into(),
            output: Some(OutputRequest::Json {
                max_bytes: 256,
                schema: Schema(serde_json::json!({"type":"object","required":["count"]})),
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    #[ignore = "requires the Linux confinement prerequisites"]
    async fn confined_tasks_keep_reports_and_decode_validated_results() -> Result<()> {
        let fixture = Fixture::new("process");
        let session = confined_session(&fixture).await?;
        assert!(session.verify().await?.proof.unwrap().network_denied);
        let mut graph = Graph::new();
        let command = graph.command_task(
            "binary",
            Launch::new(
                "/usr/bin/sh",
                ["-c", "printf '\\377'; printf err >&2; exit 7"],
            ),
        );
        let agent = graph.agent_task(
            "role",
            Launch::new("/tool", ["role"]),
            role(r#"{"count":3}"#),
        );
        let checks = graph.task("checks", |ctx| async move {
            ctx.check([
                Launch::new("/usr/bin/sh", ["-c", "exit 4"]),
                Launch::new("/usr/bin/sh", ["-c", "exit 0"]),
            ])
            .await
        });
        let outputs = session.start(&graph).await?.result().await?;
        let execution = outputs.output(command)?;
        assert_eq!(execution.report.status, Status::Failed);
        assert_eq!(execution.report.exit_code, Some(7));
        assert_eq!(execution.stdout, [255]);
        assert_eq!(execution.stderr, b"err");
        let verification = outputs.output(checks)?;
        assert_eq!(verification.commands[0].exit_code, Some(4));
        assert_eq!(verification.commands[1].exit_code, Some(0));
        assert_eq!(verification.failures.len(), 1);
        assert_eq!(verification.failures[0].reason, "exit 4");
        #[derive(serde::Deserialize)]
        struct Response {
            count: u32,
        }
        let result = outputs.output(agent)?;
        assert!(result.invocation.is_some());
        assert_eq!(result.decode::<Response>()?.count, 3);
        assert!(matches!(result.decode::<u32>(), Err(Error::Agent(_))));

        // A setup failure must not discard its sibling's settlement.
        let failed = session
            .run_slot(|ctx| async move {
                let mut missing = Launch::new("/usr/bin/sh", ["-c", "exit 0"]);
                missing.directory = Some("missing".into());
                ctx.check([missing, Launch::new("/usr/bin/sh", ["-c", "exit 8"])])
                    .await
            })
            .await;
        let Err(Error::Verification(report)) = failed else {
            panic!("expected a verification error with both settlements");
        };
        assert_eq!(report.error_code, Some("EXECUTION_FAILED"));
        assert_eq!(report.commands[1].exit_code, Some(8));
        session.close().await
    }

    #[tokio::test]
    #[ignore = "requires the Linux confinement prerequisites"]
    async fn only_the_invocations_own_propagated_agent_failure_retries() -> Result<()> {
        let fixture = Fixture::new("retry");
        let session = confined_session(&fixture).await?;
        let retry = RetryPolicy {
            corrections: 1,
            infrastructure: 0,
            delay_ms: 0,
        };
        let mut graph = Graph::new();
        let task = graph.task("correct", |ctx| async move {
            let prompt = if let Some(feedback) = &ctx.attempt().retry {
                assert_eq!(feedback.code, "INVALID_RESULT");
                r#"{"count":1}"#
            } else {
                "{}"
            };
            ctx.agent(Launch::new("/tool", ["role"]), role(prompt))
                .await
        });
        graph.retry(task, retry);
        session.start(&graph).await?.result().await?;

        let foreign = session
            .agent(Launch::new("/tool", ["role"]), role("{}"))
            .await
            .unwrap_err();
        let mut graph = Graph::new();
        let task = graph.task("foreign", move |ctx| {
            let foreign = foreign.clone();
            async move {
                if ctx.attempt().retry.is_some() {
                    return Ok(());
                }
                let local = ctx.agent(Launch::new("/tool", ["role"]), role("{}")).await;
                assert!(matches!(local, Err(Error::Agent(_))));
                Err(foreign)
            }
        });
        graph.retry(task, retry);
        assert!(matches!(
            session.start(&graph).await?.result().await,
            Err(Error::Agent(_))
        ));
        session.close().await
    }
}
