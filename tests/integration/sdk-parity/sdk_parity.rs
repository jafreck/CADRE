use cadre::{Error, Graph, Result, RunOptions, Session, Task};
use std::sync::Arc;
use tokio::sync::Notify;

fn single(name: &'static str, value: i32) -> (Graph, Task<i32>) {
    let mut graph = Graph::new();
    let task = graph.task(name, move |_| async move {
        println!("invoke {name}");
        Ok(value)
    });
    (graph, task)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let session = Session::open().await?;
    let mut graph = Graph::new();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let build = graph.task("build", {
        let entered = entered.clone();
        let release = release.clone();
        move |_| {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                println!("invoke build");
                entered.notify_one();
                release.notified().await;
                Ok(21)
            }
        }
    });
    let verify = graph.task("verify", move |ctx| async move {
        let input = ctx.output(build)?;
        println!("invoke verify {input}");
        Ok(*input * 2)
    });
    graph.depends_on(verify, build);
    let pipeline = session.start(&graph).await?;
    entered.notified().await;
    let (background, low) = single("background", 1);
    let background = session
        .start_with(&background, RunOptions::default().priority(-1))
        .await?;
    let (urgent, high) = single("urgent", 7);
    let urgent = session
        .start_with(&urgent, RunOptions::default().priority(1))
        .await?;
    let withdrawn = session
        .start_with(&single("withdrawn", 0).0, RunOptions::default().priority(2))
        .await?;
    withdrawn.cancel().await?;
    assert!(matches!(withdrawn.result().await, Err(Error::Cancelled)));
    println!("cancelled withdrawn");
    let report = |name: &'static str, run: cadre::Run, task| {
        tokio::spawn(async move {
            println!("completed {name} {}", run.result().await?.output(task)?);
            Ok::<_, cadre::Error>(())
        })
    };
    let reports = [
        report("pipeline", pipeline, verify),
        report("background", background, low),
        report("urgent", urgent, high),
    ];
    release.notify_one();
    for report in reports {
        report.await.unwrap()?;
    }
    session.close().await
}
