use cadre::{Graph, Session};

#[tokio::main(flavor = "current_thread")]
async fn main() -> cadre::Result<()> {
    let session = Session::open().await?;
    let mut graph = Graph::new();
    let documents = graph.task("documents", |_| async {
        Ok(vec!["red blue", "green yellow orange"])
    });
    let count = graph.task("count", move |ctx| async move {
        let docs = ctx.output(documents)?;
        Ok(docs
            .iter()
            .map(|doc| doc.split_whitespace().count())
            .sum::<usize>())
    });
    graph.depends_on(count, documents);

    let run = session.start(&graph).await?;
    println!("{}", run.result().await?.output(count)?);
    session.close().await
}
