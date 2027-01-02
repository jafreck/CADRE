//! Factory's interrupted success path, sharing the durable receipts with the other hosts.
#[path = "../ledger.rs"]
mod ledger;

use cadre::{
    Agent, AgentResult, Attempt, CheckGroup, CompletedAttempt, Context, Graph, Info, Launch,
    OutputRequest, Policy, PolicyCheck, Result, RunOptions, Schema, Session,
};
use ledger::Ledger;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::Notify;

#[derive(Deserialize, Serialize)]
struct WorkPlan {
    edit: String,
    details: String,
}

#[derive(Clone)]
struct Factory {
    db: Ledger,
    phase: String,
    lease: Arc<Info>,
}

fn factory(attempt: &Attempt) -> &Factory {
    attempt.context().expect("Factory run context")
}

fn attempt_id(attempt: &Attempt) -> String {
    format!("{}:{}", factory(attempt).phase, attempt.invocation)
}

fn record(db: &Ledger, attempt: &str, result: impl Serialize) -> Result<()> {
    let rows = db.query(
        "UPDATE work SET result=? WHERE attempt=? AND result IS NULL RETURNING attempt",
        json!([serde_json::to_string(&result)?, attempt]),
    )?;
    assert_eq!(rows.len(), 1, "Missing or settled Factory attempt");
    Ok(())
}

async fn before(attempt: Attempt) -> Result<()> {
    if matches!(
        attempt.callback.as_str(),
        "plan" | "implement" | "verify" | "repair" | "publish"
    ) {
        factory(&attempt).db.query(
            "INSERT INTO work(attempt, name) VALUES (?, ?)",
            json!([attempt_id(&attempt), attempt.callback]),
        )?;
    }
    Ok(())
}

async fn completed(event: CompletedAttempt) -> Result<()> {
    let attempt = &event.attempt;
    let save = |value: Value| record(&factory(attempt).db, &attempt_id(attempt), value);
    match attempt.callback.as_str() {
        "plan" => save(json!(event.output::<WorkPlan>().unwrap())),
        "repair" => save(json!(factory(attempt).last_head()?)),
        "implement" | "verify" | "publish" => save(json!(event.output::<String>().unwrap())),
        _ => Ok(()),
    }
}

async fn agent(ctx: &Context, mode: &str, options: Option<Agent>) -> Result<AgentResult> {
    let app = factory(ctx.attempt());
    let name = &ctx.attempt().callback;
    let id = attempt_id(ctx.attempt());
    let reserved = app.db.query(
        "INSERT INTO budget(attempt,name) SELECT ?,? WHERE
         (SELECT count(*) FROM budget WHERE state!='released') < 5 RETURNING attempt",
        json!([id, name]),
    )?;
    assert_eq!(reserved.len(), 1, "Budget exhausted");

    let mut launch = Launch::new("/tool", [mode]);
    launch.writable = Some(!matches!(mode, "scan" | "plan"));
    launch.evidence = ctx
        .failures()
        .iter()
        .filter_map(|failure| failure.log.as_ref())
        .filter(|log| log.complete)
        .map(|log| log.id.clone())
        .collect();
    let options = options.unwrap_or_else(|| Agent {
        prompt: name.clone(),
        ..Default::default()
    });
    let db = app.db.clone();
    let result = ctx
        .use_lease(&app.lease)
        .agent_with_settlement(launch, options, move |facts| async move {
            let state = match facts.launched {
                Some(true) => "settled",
                Some(false) => "released",
                None => "unknown",
            };
            let settled = db.query(
                "UPDATE budget SET state=?,invocation=?,tokens=?
             WHERE attempt=? AND state='reserved' RETURNING attempt",
                json!([state, facts.invocation, facts.usage.total_tokens, id]),
            )?;
            assert_eq!(settled.len(), 1);
            Ok(())
        })
        .await?;
    let outcome = result.report.agent.as_ref().unwrap();
    assert!(outcome.launched);
    assert_eq!(outcome.stop_reason.as_deref(), Some("end_turn"));
    Ok(result)
}

impl Factory {
    fn last_head(&self) -> Result<String> {
        let rows = self.db.query(
            "SELECT head FROM commits ORDER BY rowid DESC LIMIT 1",
            json!([]),
        )?;
        Ok(rows
            .first()
            .map_or(self.lease.base_sha.as_str(), |row| {
                row["head"].as_str().unwrap()
            })
            .to_owned())
    }

    async fn discover(&self, session: &Session, recording: bool) -> Result<Arc<WorkPlan>> {
        let saved = self.db.query(
            "SELECT result FROM work WHERE name='plan' AND result IS NOT NULL",
            json!([]),
        )?;
        if let Some(row) = saved.first() {
            return Ok(Arc::new(serde_json::from_str(
                row["result"].as_str().unwrap(),
            )?));
        }
        let schema: Value = serde_json::from_str(include_str!("../../fixtures/work-plan.json"))?;
        let options = Agent {
            prompt: "Return a WorkPlan".into(),
            output: Some(OutputRequest::Json {
                schema: Schema(schema.clone()),
                max_bytes: 150_000,
            }),
            transcript: recording.then(|| "planner".into()),
            ..Default::default()
        };
        let mut planning = Graph::new();
        let plan = planning.task("plan", move |ctx| {
            let options = options.clone();
            async move {
                agent(&ctx, "plan", Some(options))
                    .await?
                    .decode::<WorkPlan>()
            }
        });
        planning.output_schema(plan, schema);

        // Hold the single lane until the higher-priority planner is queued.
        let snapshot = Arc::new(
            session
                .workspace()
                .private_checkout(&self.lease.base_sha, false)
                .await?,
        );
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mut background = Graph::new();
        let scan = background.task("scan", {
            let (entered, release) = (entered.clone(), release.clone());
            move |ctx| {
                let (entered, release) = (entered.clone(), release.clone());
                async move {
                    agent(&ctx, "scan", None).await?;
                    entered.notify_one();
                    release.notified().await;
                    Ok(["scan-next"])
                }
            }
        });
        let units = background.expand("units", scan, |ids, children| {
            for id in ids.iter() {
                children.task(*id, |ctx| async move { agent(&ctx, "scan", None).await });
            }
            Ok(())
        });
        let background_options = RunOptions::default().priority(-1).context(Self {
            lease: snapshot.clone(),
            ..self.clone()
        });
        let scan_run = session.start_with(&background, background_options).await?;
        tokio::select! {
            _ = entered.notified() => (),
            result = scan_run.result() => {
                result?;
                unreachable!("scan finished before release");
            }
        }
        let plan_run = session
            .start_with(
                &planning,
                RunOptions::default().priority(1).context(self.clone()),
            )
            .await?;
        release.notify_one();
        let outputs = scan_run.result().await?;
        outputs.output(units)?.get::<AgentResult>("scan-next")?;
        session.use_lease(&snapshot).release().await?;
        plan_run.result().await?.output(plan)
    }

    async fn execute(&self, session: &Session, recording: bool) -> Result<String> {
        let plan = self.discover(session, recording).await?;
        let prior = self.db.query(
            "SELECT attempt, result FROM work WHERE name='publish'",
            json!([]),
        )?;
        let publication = self.db.query(
            "SELECT head FROM publications WHERE operation='fix/publish'",
            json!([]),
        )?;
        if let Some(receipt) = publication.first() {
            // Publish exited after the sink accepted the change but before acknowledgement.
            let verified = self
                .db
                .query("SELECT head, result FROM verified", json!([]))?;
            let head = &self.lease.head;
            assert_eq!(receipt["head"], *head);
            assert_eq!(verified[0]["head"], *head);
            assert_eq!(verified[0]["result"], serde_json::to_string(head)?);
            let work = &prior[0];
            if work["result"].is_null() {
                record(&self.db, work["attempt"].as_str().unwrap(), head)?;
            } else {
                assert_eq!(work["result"], serde_json::to_string(head)?);
            }
            return Ok(head.clone());
        }
        assert!(prior.is_empty(), "Unconfirmed Factory publication");

        let mut graph = Graph::new();
        let verify = graph.task("verify", check);
        graph.output_schema(verify, json!({"type": "string"}));
        if self.lease.head == self.lease.base_sha {
            let implement = graph.task("implement", move |ctx| {
                let plan = plan.clone();
                async move { edit(&ctx, &plan.edit).await }
            });
            graph.depends_on(verify, implement);
        }
        graph.verify(verify, "repair", 2, |ctx| async move {
            assert_eq!(ctx.failures().len(), 2);
            edit(&ctx, "repair").await?;
            Ok(())
        });
        let publish = graph.task("publish", move |ctx| async move {
            let app = factory(ctx.attempt());
            let verified = ctx.output(verify)?;
            app.db.query(
                "INSERT INTO publication_calls VALUES ('fix/publish', ?)",
                json!([attempt_id(ctx.attempt())]),
            )?;
            let info = ctx.use_lease(&app.lease).inspect().await?;
            assert!(info.clean && info.base_sha == app.lease.base_sha && info.head == *verified);
            app.db.query(
                "INSERT INTO publications VALUES ('fix/publish', ?) ON CONFLICT DO NOTHING",
                json!([info.head]),
            )?;
            let saved = app.db.query(
                "SELECT head FROM publications WHERE operation='fix/publish'",
                json!([]),
            )?;
            assert_eq!(saved[0]["head"], info.head);
            if app.phase == "publish" {
                std::process::exit(75);
            }
            Ok(info.head)
        });
        graph.depends_on(publish, verify);
        let run = session
            .start_with(
                &graph,
                RunOptions::default().priority(1).context(self.clone()),
            )
            .await?;
        Ok(run.result().await?.output(publish)?.as_ref().clone())
    }
}

async fn edit(ctx: &Context, mode: &str) -> Result<String> {
    let app = factory(ctx.attempt());
    let name = &ctx.attempt().callback;
    let id = attempt_id(ctx.attempt());
    let parent = app.last_head()?;
    agent(ctx, mode, None).await?;
    let workspace = ctx.use_lease(&app.lease);
    let tree = workspace.stage(&parent).await?.staged_tree.unwrap();
    let intent = app.db.query(
        "UPDATE work SET parent=?, tree=? WHERE attempt=? RETURNING attempt",
        json!([parent, tree, id]),
    )?;
    assert_eq!(intent.len(), 1);
    let operation = format!("fix/{name}");
    let commit = workspace
        .commit_if_tree(format!("Factory {name} {id} {operation}"), parent, tree)
        .await?;
    assert!(commit.clean);
    app.db.query(
        "INSERT INTO commits VALUES (?, ?, ?, ?)",
        json!([name, commit.head, id, operation]),
    )?;
    Ok(commit.head)
}

async fn check(ctx: Context) -> Result<String> {
    let app = factory(ctx.attempt());
    let workspace = ctx.use_lease(&app.lease);
    let info = workspace.diff().await?;
    assert!(info.clean && info.head == app.last_head()?);
    if app.phase == "interrupt" {
        std::process::exit(75);
    }
    let iteration = ctx.attempt().iteration;
    let command = |side: &str| {
        let mut launch = Launch::new("/usr/bin/python3", ["-I", "check.py", side]);
        launch.log = Some(format!("{side}-{iteration}"));
        launch
    };
    let allowed = info.changed_paths.is_some_and(|paths| paths == ["value"]);
    let report = workspace
        .check(CheckGroup {
            commands: vec![command("left"), command("right")],
            policies: vec![PolicyCheck {
                name: "diff-guard".into(),
                failure: (!allowed).then(|| "unexpected change".into()),
            }],
            ..Default::default()
        })
        .await?;
    assert_eq!(report.revision.as_ref(), Some(&info.head));
    app.db.query(
        "INSERT INTO checks VALUES (?, ?, ?, ?)",
        json!([
            iteration,
            info.head,
            serde_json::to_string(&report)?,
            attempt_id(ctx.attempt())
        ]),
    )?;
    Ok(info.head)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let [directory, base, scenario, phase]: [String; 4] = std::env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .expect("Run make factory");
    let root = PathBuf::from(directory);
    let db = Ledger::new(root.join("ledger.db"));
    assert!(
        db.query("SELECT * FROM pending", json!([]))?.is_empty(),
        "Factory requires reconciliation"
    );
    let commits = db.query(
        "SELECT head FROM commits ORDER BY rowid DESC LIMIT 1",
        json!([]),
    )?;
    let expected = commits
        .first()
        .map(|row| row["head"].as_str().unwrap().to_owned());
    let recording = scenario == "recorded" && phase == "interrupt";
    let policy = Policy {
        root: root.join("branches"),
        writable: true,
        tool: Some(std::fs::canonicalize("tests/fixtures/acp_peer.py")?),
        command_directory: Some(root.join("commands").join(&phase)),
        transcript_directory: recording.then(|| root.join("logs")),
        ..Default::default()
    };
    let session = Session::builder()
        .policy(policy)
        .repository(root.join("repo"))
        .on_before_attempt(before)
        .on_attempt_completed(completed)
        .open()
        .await?;
    let lease = session
        .workspace()
        .checkout("fix", "main", &base, expected)
        .await?;
    assert!(lease.clean && lease.base_sha == base);
    let proof = session.use_lease(&lease).verify().await?.proof.unwrap();
    assert!(proof.network_denied && proof.protected_write_denied && proof.workspace_writable);
    db.query(
        "INSERT INTO openings VALUES (?, ?, ?)",
        json!([phase, lease.head, serde_json::to_string(&proof)?]),
    )?;
    let app = Factory {
        db,
        phase,
        lease: Arc::new(lease),
    };
    let head = app.execute(&session, recording).await?;
    assert!(*session.run_slot(|_| async { Ok(true) }).await?);
    session.use_lease(&app.lease).release().await?;
    session.close().await?;
    println!("{head}");
    Ok(())
}
