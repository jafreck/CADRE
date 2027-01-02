use cadre::{Error, Graph, Result, RunOptions, Session};
use std::sync::{Arc, Mutex};
use tokio::sync::{Barrier, Notify, Semaphore};

async fn lanes(width: u32) -> Result<()> {
    let session = Session::builder()
        .lane("work", width)
        .lane("git", 1)
        .open()
        .await?;
    let entered = Arc::new(Barrier::new(width as usize + 1));
    let release = Arc::new(Semaphore::new(0));
    let mut holds = Graph::new();
    for index in 0..width {
        let entered = entered.clone();
        let release = release.clone();
        let hold = holds.task(index.to_string(), move |_| {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                entered.wait().await;
                release.acquire().await.unwrap().forget();
                Ok(())
            }
        });
        holds.lane(hold, "work");
    }
    let holds = session.start(&holds).await?;
    entered.wait().await;
    let mut setup = Graph::new();
    let git = setup.task("setup", |_| async { Ok("setup") });
    setup.lane(git, "git");
    assert_eq!(
        *session.start(&setup).await?.result().await?.output(git)?,
        "setup"
    );

    let order = Arc::new(Mutex::new(Vec::new()));
    let leaf = |graph: &mut Graph, name: &'static str, weight| {
        let order = order.clone();
        let task = graph.task(name, move |_| {
            order.lock().unwrap().push(name);
            async { Ok(()) }
        });
        graph.lane(task, "work").weight(task, weight);
        task
    };
    let mut chain = Graph::new();
    let app = leaf(&mut chain, "app", 100);
    let second = leaf(&mut chain, "a2", 5);
    let first = leaf(&mut chain, "a1", 10);
    chain.chain([first, second, app]);
    let tails = session.plan(&chain).await?.tails;
    assert_eq!([tails["a1"], tails["a2"], tails["app"]], [115, 105, 100]);
    let mut background = Graph::new();
    leaf(&mut background, "b1", 50);
    let mut urgent = Graph::new();
    leaf(&mut urgent, "fix", 1);
    let background = session.start(&background).await?;
    let migration = session.start(&chain).await?;
    let urgent = session
        .start_with(&urgent, RunOptions::default().priority(10))
        .await?;
    assert!(order.lock().unwrap().is_empty());
    release.add_permits(width as usize);
    tokio::try_join!(
        holds.result(),
        urgent.result(),
        migration.result(),
        background.result()
    )?;
    let order = order.lock().unwrap().clone();
    assert_eq!(order[0], "fix");
    if width == 1 {
        assert_eq!(order, ["fix", "a1", "a2", "app", "b1"]);
    }
    println!(
        "width={width} tails={},{} first={} leaves={}",
        tails["a1"],
        tails["a2"],
        order[0],
        order.len()
    );
    session.close().await
}

#[derive(Default)]
struct Scan {
    started: usize,
    active: usize,
    peak: usize,
    joined: bool,
    full: Arc<Notify>,
}

struct Active(Arc<Mutex<Scan>>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.lock().unwrap().active -= 1;
    }
}

async fn scan(session: &Session, width: usize, size: usize, cancel: bool) -> Result<()> {
    let mut graph = Graph::new();
    let scan = Arc::new(Mutex::new(Scan::default()));
    let full = scan.lock().unwrap().full.clone();
    let source = graph.task("discover", move |_| async move {
        Ok((1..=size).collect::<Vec<_>>())
    });
    let state = scan.clone();
    let leaves = graph.expand("scan", source, move |units, children| {
        for &n in units.iter() {
            let state = state.clone();
            children.task(format!("unit-{n}"), move |_| {
                let state = state.clone();
                async move {
                    let _active = Active(state.clone());
                    let ready = {
                        let mut scan = state.lock().unwrap();
                        scan.started += 1;
                        scan.active += 1;
                        scan.peak = scan.peak.max(scan.active);
                        if scan.active == width {
                            scan.full.notify_waiters();
                            scan.full.notify_one();
                        }
                        scan.full.clone()
                    };
                    if cancel {
                        std::future::pending::<()>().await;
                    } else if state.lock().unwrap().started < width {
                        ready.notified().await;
                    }
                    Ok(n)
                }
            });
        }
        Ok(())
    });
    let state = scan.clone();
    let summary = graph.task("summary", move |ctx| {
        let state = state.clone();
        async move {
            state.lock().unwrap().joined = true;
            let outputs = ctx.output(leaves)?;
            assert_eq!(outputs.len(), size);
            let mut total = 0;
            for n in 1..=size {
                let value = *outputs.get::<usize>(&format!("unit-{n}"))?;
                assert_eq!(value, n);
                total += value;
            }
            Ok(total)
        }
    });
    graph.depends_on(summary, leaves);
    let run = session.start(&graph).await?;
    if cancel {
        full.notified().await;
        run.cancel().await?;
        assert!(matches!(run.result().await, Err(Error::Cancelled)));
        let scan = scan.lock().unwrap();
        assert!(!scan.joined);
        assert_eq!(scan.started, width);
        println!("cancel drained={} joined=0", scan.started);
    } else {
        let total = *run.result().await?.output(summary)?;
        let scan = scan.lock().unwrap();
        assert_eq!(total, size * (size + 1) / 2);
        assert_eq!(scan.started, size);
        println!(
            "scan width={width} leaves={size} peak={} total={total}",
            scan.peak
        );
    }
    let scan = scan.lock().unwrap();
    assert_eq!(scan.active, 0);
    assert_eq!(scan.peak, width);
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    for width in [1, 4] {
        lanes(width).await?;
    }
    for width in [1, 4] {
        let session = Session::builder().lane("default", width).open().await?;
        for size in [32, 320] {
            scan(&session, width as usize, size, false).await?;
        }
        if width == 4 {
            scan(&session, 4, 32, true).await?;
        }
        session.close().await?;
    }
    Ok(())
}
