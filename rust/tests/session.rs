use cadre::{AttemptStatus, Error, Graph, Result, RunOptions, Session};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[tokio::test]
async fn planning_checks_the_same_repair_lane_as_start() -> Result<()> {
    let session = Session::open().await?;
    let mut graph = Graph::new();
    let body = graph.task("check", |_| async { Ok(()) });
    graph
        .verify(body, "repair", 2, |_| async { Ok(()) })
        .repair_lane(body, "missing");
    for error in [
        session.plan(&graph).await.err(),
        session.start(&graph).await.err(),
    ] {
        assert!(matches!(error, Some(Error::Graph(message)) if message == "unknown repair lane"));
    }
    session.close().await
}

#[tokio::test]
async fn map_items_can_meet_on_an_independent_lane() -> Result<()> {
    let session = Session::builder().lane("work", 2).open().await?;
    let mut graph = Graph::new();
    let source = graph.task("source", |_| async { Ok(vec![1, 2]) });
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let items = graph.map("items", source, move |&n, _, _| {
        let barrier = barrier.clone();
        async move {
            barrier.wait().await;
            Ok(n)
        }
    });
    graph.lane(items, "work");
    let run = session.start(&graph).await?;
    let outputs = tokio::time::timeout(std::time::Duration::from_secs(5), run.result())
        .await
        .unwrap()?;
    assert_eq!(outputs.output(items)?.len(), 2);
    session.close().await
}

#[tokio::test]
async fn native_values_and_task_identity_survive_concurrent_reuse() -> Result<()> {
    struct Native(u32);
    let session = Session::builder().lane("default", 2).open().await?;
    let mut other = Graph::new();
    let foreign = other.task("source", |_| async { Ok(Native(0)) });
    let mut graph = Graph::new();
    let source = graph.task("source", |ctx| async move {
        Ok(Native(*ctx.attempt().context::<u32>().unwrap()))
    });
    let consumer = graph.task("consumer", move |ctx| async move {
        assert!(ctx.output(foreign).is_err());
        ctx.output(source)
    });
    graph.depends_on(consumer, source);
    let (a, b) = tokio::try_join!(
        session.start_with(&graph, RunOptions::default().context(1u32)),
        session.start_with(&graph, RunOptions::default().context(2u32)),
    )?;
    for (run, expected) in [(a, 1), (b, 2)] {
        let outputs = run.result().await?;
        let value = outputs.output(source)?;
        assert_eq!(value.0, expected);
        assert!(Arc::ptr_eq(&value, outputs.output(consumer)?.as_ref()));
        assert!(outputs.output(foreign).is_err());
    }
    graph.depends_on(consumer, foreign);
    assert!(matches!(session.start(&graph).await, Err(Error::Graph(_))));
    session.close().await
}

#[tokio::test]
async fn invalid_outputs_never_reach_completion_or_dependents() -> Result<()> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let completed = seen.clone();
    let session = Session::builder()
        .on_attempt_completed(move |event| {
            completed.lock().unwrap().push(event.attempt.task);
            async { Ok(()) }
        })
        .open()
        .await?;
    let mut graph = Graph::new();
    let source = graph.task("source", |_| async { Ok("not an integer") });
    graph.output_schema(source, serde_json::json!({"type":"integer"}));
    let sink = graph.task("sink", |_| async { Ok(()) });
    graph.depends_on(sink, source);
    assert!(session.start(&graph).await?.result().await.is_err());
    assert!(seen.lock().unwrap().is_empty());
    session.close().await
}

#[tokio::test]
async fn pause_holds_dependents_but_not_other_runs() -> Result<()> {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let trace = seen.clone();
    let session = Session::builder()
        .on_attempt_settled(move |event| {
            trace
                .lock()
                .unwrap()
                .push((event.attempt.task, event.status));
        })
        .open()
        .await?;
    let mut graph = Graph::new();
    let wait = release.clone();
    let notify = entered.clone();
    let first = graph.task("first", move |_| {
        let wait = wait.clone();
        notify.notify_one();
        async move {
            wait.notified().await;
            Ok(())
        }
    });
    let second = graph.task("second", |_| async { Ok(()) });
    graph.chain([first, second]);
    let run = session.start(&graph).await?;
    entered.notified().await;
    run.pause().await?;
    release.notify_one();
    session.run_slot(|_| async { Ok(()) }).await?;
    assert_eq!(
        *seen.lock().unwrap(),
        [
            ("first".into(), AttemptStatus::Success),
            ("slot".into(), AttemptStatus::Success),
        ]
    );
    run.resume().await?;
    run.result().await?;
    assert_eq!(seen.lock().unwrap().last().unwrap().0, "second");
    session.close().await
}

#[tokio::test]
async fn cancellation_drains_acknowledgement_and_preserves_its_error() -> Result<()> {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let wait = release.clone();
    let notify = entered.clone();
    let session = Session::builder()
        .on_attempt_completed(move |event| {
            let wait = wait.clone();
            assert_eq!(event.output::<i32>(), Some(&21));
            notify.notify_one();
            async move {
                wait.notified().await;
                Err(std::io::Error::other("ledger unavailable").into())
            }
        })
        .open()
        .await?;
    let mut graph = Graph::new();
    graph.task("build", |_| async { Ok(21) });
    let run = session.start(&graph).await?;
    entered.notified().await;
    run.cancel().await?;
    tokio::select! {
        biased;
        _ = run.result() => panic!("cancelled before acknowledgement settled"),
        _ = std::future::ready(()) => {}
    }
    release.notify_one();
    assert!(matches!(run.result().await, Err(Error::Cancelled)));
    let errors = run.hook_errors();
    assert_eq!(errors[0].to_string(), "ledger unavailable");
    assert!(
        std::error::Error::source(&errors[0])
            .unwrap()
            .is::<std::io::Error>()
    );
    session.close().await
}

#[tokio::test]
async fn approval_failure_is_local_and_shutdown_cancels_active_work() -> Result<()> {
    let session = Session::builder()
        .on_before_attempt(|attempt| async move {
            if attempt.task == "blocked" {
                return Err(Error::Callback("denied".into()));
            }
            Ok(())
        })
        .open()
        .await?;
    let mut graph = Graph::new();
    graph.task("blocked", |_| async { Ok(()) });
    assert!(
        matches!(session.start(&graph).await?.result().await, Err(Error::Callback(message)) if message == "denied")
    );
    let mut active = Graph::new();
    let entered = Arc::new(Notify::new());
    let notify = entered.clone();
    active.task("running", move |_| {
        notify.notify_one();
        std::future::pending::<Result<()>>()
    });
    let run = session.start(&active).await?;
    entered.notified().await;
    session.close().await?;
    assert!(matches!(run.result().await, Err(Error::Cancelled)));
    Ok(())
}
