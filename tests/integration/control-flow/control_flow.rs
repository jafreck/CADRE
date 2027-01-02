use cadre::{Graph, Reason, Result, RunOptions, Session};
use std::sync::{Arc, Mutex};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    for width in [1, 3] {
        let events = Arc::new(Mutex::new(Vec::new()));
        let trace = events.clone();
        let session = Session::builder()
            .lane("default", width)
            .on_before_attempt(move |attempt| {
                trace
                    .lock()
                    .unwrap()
                    .push(format!("{}:{}", attempt.task, attempt.iteration));
                async { Ok(()) }
            })
            .open()
            .await?;

        let mut graph = Graph::new();
        let discover = graph.task("discover", |ctx| async move {
            Ok(if ctx.attempt().context::<&str>() == Some(&"dirty") {
                vec!["a", "b", "a"]
            } else {
                vec![]
            })
        });
        let analysis = graph.map("analysis", discover, |&file, index, _| async move {
            Ok(format!("{file}{index}"))
        });

        let mut edits = Graph::new();
        let fix = edits.loop_until(
            "fix",
            100_000,
            |_, children| {
                let edit = children.task("edit", |ctx| async move { Ok(ctx.attempt().iteration) });
                let check =
                    children.task(
                        "check",
                        move |ctx| async move { Ok(*ctx.output(edit)? == 2) },
                    );
                children.chain([edit.id(), check.id()]);
                Ok(())
            },
            |state| Ok(*state.previous.unwrap().get::<bool>("check")?),
        );
        edits.require_convergence(fix, true);

        let mut unused = Graph::new();
        unused.task::<(), _, _>("unused", |_| async { panic!("unselected case ran") });
        let select = graph.branch(
            "select",
            move |outputs| Ok((!outputs.output(analysis)?.is_empty()).then(|| "edit".into())),
            [("edit", edits), ("unused", unused)],
        );
        graph.depends_on(select, analysis);
        let consume = graph.task("consume", move |ctx| async move {
            let choice = ctx.output(select)?;
            if choice.selected.is_none() {
                assert!(choice.outputs.is_empty());
                return Ok("skip");
            }
            assert_eq!(choice.selected.as_deref(), Some("edit"));
            let result = choice.outputs.output(fix)?;
            assert_eq!(result.iterations.len(), 2);
            for (outputs, (edit, check)) in result.iterations.iter().zip([(1, false), (2, true)]) {
                assert_eq!(*outputs.get::<u32>("edit")?, edit);
                assert_eq!(*outputs.get::<bool>("check")?, check);
            }
            assert_eq!(result.reason, Reason::Until);
            Ok("until")
        });
        graph.depends_on(consume, select);
        session.plan(&graph).await?;
        assert!(events.lock().unwrap().is_empty());
        for context in ["dirty", "clean"] {
            let run = session
                .start_with(&graph, RunOptions::default().context(context))
                .await?;
            let result = run.result().await?;
            let analysis = result.output(analysis)?;
            let files: Vec<_> = analysis.iter().map(|file| file.as_str()).collect();
            let outcome = *result.output(consume)?;
            let trace = std::mem::take(&mut *events.lock().unwrap());
            if context == "dirty" {
                assert_eq!(files, ["a0", "b1", "a2"]);
                assert_eq!(outcome, "until");
                assert_eq!(
                    trace,
                    [
                        "discover:1",
                        "0:1",
                        "1:1",
                        "2:1",
                        "edit:1",
                        "check:1",
                        "edit:2",
                        "check:2",
                        "consume:1",
                    ]
                );
            } else {
                assert!(files.is_empty());
                assert_eq!(outcome, "skip");
                assert_eq!(trace, ["discover:1", "consume:1"]);
            }
            println!("width={width} {context} {} -> {outcome}", trace.join(","));
        }
        session.close().await?;
    }
    Ok(())
}
