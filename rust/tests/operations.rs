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
    async fn check_groups_must_fit_the_configured_session_capacity() -> Result<()> {
        let fixture = Fixture::new("capacity");
        let session = Session::builder()
            .limits(cadre::Limits {
                max_processes: 1,
                ..Default::default()
            })
            .policy(fixture.policy())
            .open()
            .await?;
        let result = session
            .run_slot(|ctx| async move {
                let command = Launch::new("/usr/bin/true", [] as [&str; 0]);
                ctx.check([command.clone(), command]).await
            })
            .await;
        expect_code(result, "INVALID_REQUEST");
        session.close().await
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
    async fn direct_process_bursts_wait_beyond_the_admission_window() -> Result<()> {
        let fixture = Fixture::new("burst");
        let session = std::sync::Arc::new(
            Session::builder()
                .limits(cadre::Limits {
                    max_processes: 2,
                    max_callbacks: 1,
                    ..Default::default()
                })
                .policy(fixture.policy())
                .open()
                .await?,
        );
        let mut work = tokio::task::JoinSet::new();
        for i in 0..100 {
            let session = session.clone();
            work.spawn(async move {
                let result = session
                    .exec(Launch::new("/usr/bin/echo", [i.to_string()]))
                    .await?;
                assert_eq!(result.stdout, format!("{i}\n").as_bytes());
                Ok::<_, Error>(())
            });
        }
        while let Some(done) = work.join_next().await {
            done.unwrap()?;
        }
        std::sync::Arc::into_inner(session).unwrap().close().await
    }

    #[tokio::test]
    #[ignore = "requires the Linux confinement prerequisites"]
    async fn cancellation_drains_agent_usage_even_after_dropping_the_callback() -> Result<()> {
        use std::{sync::Arc, time::Duration};
        use tokio::sync::{Notify, mpsc};
        let fixture = Fixture::new("metered");
        let policy = Policy {
            writable: true,
            tool: Some(fs::canonicalize("../tests/fixtures/acp_peer.py")?),
            ..fixture.policy()
        };
        let ready = policy.root.join("ready");
        let session = Session::builder()
            .policy(policy)
            .lane("default", 2)
            .open()
            .await?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let mut graph = Graph::new();
        graph.task("metered", {
            let release = release.clone();
            move |ctx| {
                let (tx, release) = (tx.clone(), release.clone());
                async move {
                    ctx.agent_with_settlement(
                        Launch::new("/tool", ["metered"]),
                        Agent::default(),
                        move |facts| async move {
                            tx.send(facts).unwrap();
                            release.notified().await;
                            Err(Error::Callback("ledger unavailable".into()))
                        },
                    )
                    .await
                }
            }
        });
        let run = session.start(&graph).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            run.cancel().await.unwrap();
            let facts = rx.recv().await.unwrap();
            assert_eq!(facts.status, Status::Cancelled);
            assert_eq!(facts.launched, Some(true));
            assert_eq!(facts.usage.total_tokens, Some(12));
            assert!(facts.invocation.is_some());
            session.run_slot(|_| async { Ok(()) }).await.unwrap();
            tokio::select! {
                biased;
                _ = run.result() => panic!("run finished before the ledger write"),
                _ = std::future::ready(()) => {}
            }
            release.notify_one();
            assert!(matches!(run.result().await, Err(Error::Cancelled)));
        })
        .await
        .unwrap();
        assert_eq!(run.hook_errors()[0].to_string(), "ledger unavailable");
        assert!(rx.try_recv().is_err());
        session.close().await
    }

    #[tokio::test]
    #[ignore = "requires the Linux confinement prerequisites"]
    async fn close_drains_an_abandoned_direct_call_waiting_on_quota() -> Result<()> {
        let fixture = Fixture::new("queued");
        let session = Session::builder()
            .policy(Policy {
                writable: true,
                tool: Some(fs::canonicalize("../tests/fixtures/acp_peer.py")?),
                ..fixture.policy()
            })
            .open()
            .await?;
        let agent = Agent {
            quota_key: Some("limited".into()),
            ..Agent::default()
        };
        let denied = session
            .agent(Launch::new("/tool", ["long-limit"]), agent.clone())
            .await;
        assert!(matches!(denied, Err(Error::Agent(_))));
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let queued = session.agent_with_settlement(
                Launch::new("/tool", ["role"]),
                agent,
                move |facts| async move {
                    tx.send(facts).unwrap();
                    Err(Error::Callback("direct settlement failed".into()))
                },
            );
            tokio::select! {
                biased;
                _ = queued => panic!("quota wait ended early"),
                result = session.run_slot(|_| async { Ok(()) }) => { result?; }
            }
        }
        assert!(
            matches!(session.close().await, Err(Error::Callback(message)) if message == "direct settlement failed")
        );
        let facts = rx.await.unwrap();
        assert_eq!(facts.status, Status::Cancelled);
        assert_eq!(facts.launched, Some(false));
        assert_eq!(facts.usage.total_tokens, None);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires the Linux confinement prerequisites"]
    async fn each_agent_settles_and_a_failed_write_cannot_be_swallowed() -> Result<()> {
        let fixture = Fixture::new("writes");
        let session = confined_session(&fixture).await?;
        let call = || Launch::new("/tool", ["role"]);
        let result = session
            .run_slot(move |ctx| async move {
                ctx.agent_with_settlement(call(), role(r#"{"count":1}"#), |event| async move {
                    assert_eq!(event.status, Status::Completed);
                    assert_eq!(event.usage.total_tokens, Some(12));
                    Ok(())
                })
                .await?;
                let result = ctx
                    .agent_with_settlement(call(), role("{}"), |event| async move {
                        assert_eq!(event.error_code, Some("INVALID_RESULT"));
                        assert_eq!(event.usage.total_tokens, Some(12));
                        Err(Error::Callback("write failed".into()))
                    })
                    .await;
                assert!(result.is_err());
                Ok(())
            })
            .await;
        assert!(matches!(result, Err(Error::Callback(message)) if message == "write failed"));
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
