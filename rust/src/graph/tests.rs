use crate::{Error, Graph, Reason, Result, Session};

#[tokio::test]
async fn map_keeps_input_order_and_imports_a_numeric_source_by_identity() -> Result<()> {
    struct Item(usize);
    let mut graph = Graph::new();
    let source = graph.task("1", |_| async { Ok((0..12).map(Item).collect::<Vec<_>>()) });
    let mapped = graph.map("copy", source, move |item, i, ctx| {
        let n = item.0;
        async move {
            assert_eq!(ctx.output(source)?[i].0, n);
            Ok(Item(n))
        }
    });
    let mut other = Graph::new();
    let foreign = other.task("1", |_| async { Ok(Vec::<Item>::new()) });
    let session = Session::open().await?;
    let outputs = session.start(&graph).await?.result().await?;
    assert!(outputs.output(foreign).is_err());
    let items = outputs.output(mapped)?;
    assert!(items.iter().map(|item| item.0).eq(0..12));
    session.close().await
}

#[tokio::test]
async fn recovery_uses_the_original_error_and_omits_the_failed_body() -> Result<()> {
    let mut graph = Graph::new();
    let input = graph.task("recover", |_| async { Ok(42) });
    let retry = graph.loop_until(
        "retry",
        2,
        move |state, children| {
            assert!(state.previous.is_none());
            let work = children.task("work", move |ctx| async move {
                if ctx.attempt().iteration == 1 {
                    return Err(Error::Callback("failed round".into()));
                }
                Ok(*ctx.output(input)?)
            });
            children.depends_on(work, input);
            Ok(())
        },
        |state| Ok(state.iteration == 2),
    );
    graph
        .depends_on(retry, input)
        .require_convergence(retry, true);
    graph.recover(retry, move |ctx, error| async move {
        assert_eq!(ctx.attempt().task, "recover1");
        assert_eq!(*ctx.output(input)?, 42);
        assert!(matches!(error, Error::Callback(s) if s == "failed round"));
        Ok(())
    });
    let session = Session::open().await?;
    let result = session.start(&graph).await?.result().await?.output(retry)?;
    assert_eq!(result.reason, Reason::Until);
    assert_eq!(result.iterations.len(), 1);
    assert_eq!(*result.iterations[0].get::<i32>("work")?, 42);
    session.close().await
}
