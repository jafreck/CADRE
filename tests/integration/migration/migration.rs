//! The application owns the migration ledger, private history and integration CAS.
#[path = "../ledger.rs"]
mod ledger;

use cadre::{
    Agent, Context, Error, Graph, Info, Launch, OutputRequest, Outputs, Policy, Result, Schema,
    Session, Task,
};
use ledger::Ledger;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

const BRANCH: &str = "refs/heads/migration";

struct Migration {
    root: PathBuf,
    db: Ledger,
    prior: BTreeMap<String, String>,
    roles: Value,
    undo: bool,
}

enum Ready {
    Header,
    Reason(String),
    Draft(Info),
}

fn shell(args: &[&str]) -> Launch {
    let mut launch = Launch::new("/usr/bin/sh", args.iter().copied());
    launch.inputs = vec!["source".into(), "attachment".into()];
    launch
}

impl Migration {
    fn git(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("/usr/bin/git")
            .current_dir(self.root.join("repo"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(Error::Callback(
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().into())
    }

    fn record(&self, name: &str, value: &str) -> Result<()> {
        self.db
            .query("INSERT INTO receipts VALUES (?, ?)", json!([name, value]))?;
        Ok(())
    }

    fn initial(&self) -> bool {
        !self.prior.contains_key("reason")
    }

    fn pin(&self) -> &str {
        if self.undo {
            &self.prior["T-3"]
        } else {
            self.prior.get("header").unwrap_or(&self.prior["base"])
        }
    }

    async fn role(&self, ctx: &Context, name: &str) -> Result<Value> {
        let answers: Value =
            serde_json::from_slice(&std::fs::read(self.root.join("answers.json"))?)?;
        let answer = match name {
            "plan-unit" => &answers[if self.undo { "undo" } else { "initial" }],
            "replan" => &answers["patches"][&self.prior["reason"]],
            "task" => &answers["failure"],
            _ => unreachable!(),
        };
        let mut launch = Launch::new("/tool", ["role"]);
        launch.writable = Some(false);
        let agent = Agent {
            prompt: answer.to_string(),
            output: Some(OutputRequest::Json {
                schema: Schema(self.roles[name]["schema"].clone()),
                max_bytes: 8192,
            }),
            ..Agent::default()
        };
        let lease = ctx.workspace().private_checkout(self.pin(), false).await?;
        let target = ctx.use_lease(&lease);
        let result = target.agent(launch, agent).await;
        target.release().await?;
        result?.decode()
    }

    fn validate(&self, ids: Vec<String>) -> Result<Vec<String>> {
        // Agent responses select tasks, never scripts or writable paths.
        let mut paths = HashSet::new();
        for key in ids.iter().filter(|key| *key != "T-1") {
            let path = self.roles["task"]["edits"][key][0]
                .as_str()
                .ok_or_else(|| Error::Callback("unsupported migration plan".into()))?;
            if !paths.insert(path) {
                return Err(Error::Callback("overlapping writers".into()));
            }
        }
        let supported = if self.initial() {
            ids == ["T-1", "T-2"]
        } else if self.undo {
            ids == ["T-5"]
        } else {
            ids == ["T-3", "T-4"] || ids == ["T-3", "T-6"]
        };
        if !supported {
            return Err(Error::Callback("unsupported migration plan".into()));
        }
        Ok(ids)
    }

    async fn discover(self: Arc<Self>, ctx: Context) -> Result<Vec<String>> {
        let (name, field) = if self.initial() || self.undo {
            ("plan-unit", "tasks")
        } else if let Some(patch) = self.prior.get("patch") {
            return self.validate(serde_json::from_str(patch)?);
        } else {
            ("replan", "planPatch")
        };
        let plan = self.role(&ctx, name).await?;
        if plan["status"] != "pass" {
            return Err(Error::Callback("planning failed".into()));
        }
        let ids = self.validate(serde_json::from_value(plan[field].clone())?)?;
        if name == "replan" {
            self.record("patch", &serde_json::to_string(&ids)?)?;
        }
        Ok(ids)
    }

    async fn work(
        self: Arc<Self>,
        ctx: Context,
        tokenizer: Option<Task<String>>,
        ready: mpsc::UnboundedSender<Ready>,
    ) -> Result<String> {
        let key = ctx.attempt().task.as_str();
        if key == "T-1" {
            let reply = self.role(&ctx, "task").await?;
            let reason = reply["replanReason"]
                .as_str()
                .filter(|s| !s.is_empty() && reply["status"] == "failed")
                .ok_or_else(|| Error::Callback("expected a replan reason".into()))?;
            ready.send(Ready::Reason(reason.into())).unwrap();
            return Ok(reason.into());
        }

        let [path, script]: [String; 2] =
            serde_json::from_value(self.roles["task"]["edits"][key].clone())?;
        let base = if let Some(task) = tokenizer {
            ctx.output(task)?.to_string()
        } else if key == "T-6" {
            self.prior["T-3"].clone()
        } else {
            self.pin().into()
        };
        let lease = ctx.workspace().private_checkout(&base, true).await?;
        let target = ctx.use_lease(&lease);
        if key == "header" {
            let mut probe = Launch::new("/usr/bin/cmp", ["-s", "left", "/inputs/attachment"]);
            probe.inputs.push("attachment".into());
            assert_eq!(target.exec(probe).await?.report.exit_code, Some(1));
            self.record("spent", "1")?;
        }
        let edit_result = target.exec(shell(&["-ec", &script])).await?;
        assert_eq!(edit_result.report.exit_code, Some(0));
        if key == "T-2" {
            // The application retains the lease across cancellation of this callback.
            ready.send(Ready::Draft(lease)).unwrap();
            return std::future::pending().await;
        }
        let head = target.commit(key, base).await?.head;
        let diff = target.diff().await?;
        target.release().await?;
        if !diff.clean || diff.changed_paths != Some(vec![path]) {
            return Err(Error::Callback("unexpected migration diff".into()));
        }
        self.record(key, &head)?;
        if key == "header" {
            ready.send(Ready::Header).unwrap();
        }
        Ok(head)
    }

    fn merge(&self, ids: &[String], children: &Outputs) -> Result<String> {
        let mut head = self.pin().to_owned();
        for key in ids {
            let candidate = match self.prior.get(key) {
                Some(head) => head.clone(),
                None => children.get::<String>(key)?.to_string(),
            };
            let parent = self.git(&["rev-parse", &format!("{candidate}^")])?;
            if parent == head {
                head = candidate;
                continue;
            }
            // Only the validated T-3/T-4 plan can produce disjoint siblings.
            if key != "T-4" || parent != self.pin() {
                return Err(Error::Callback("unexpected candidate ancestry".into()));
            }
            if let Some(stale) = self.prior.get("stale") {
                if stale != &candidate {
                    return Err(Error::Callback("changed stale candidate".into()));
                }
            } else {
                self.record("stale", &candidate)?;
            }
            let tree = self.git(&["merge-tree", "--write-tree", &head, &candidate])?;
            head = self.git(&[
                "commit-tree",
                &tree,
                "-p",
                &head,
                "-p",
                &candidate,
                "-m",
                "Combine reader",
            ])?;
        }
        Ok(head)
    }

    async fn verify(self: Arc<Self>, ctx: Context, merged: Task<String>) -> Result<String> {
        let head = ctx.output(merged)?.to_string();
        let lines: Vec<String> = serde_json::from_value(self.roles["task"]["verify"].clone())?;
        let command = shell(&[
            "-ec",
            &lines.join("\n"),
            "check",
            if self.undo { "tokens:" } else { "" },
        ]);
        let lease = ctx.workspace().private_checkout(&head, false).await?;
        let target = ctx.use_lease(&lease);
        let result = target.check([command]).await;
        target.release().await?;
        let report = result?;
        if !report.failures.is_empty() || report.revision.as_ref() != Some(&head) {
            return Err(Error::Callback("candidate verification failed".into()));
        }
        Ok(head)
    }

    async fn migrate(self: &Arc<Self>, session: &Session) -> Result<Option<String>> {
        let (ready, mut events) = mpsc::unbounded_channel();
        let mut graph = Graph::new();
        let app = self.clone();
        let worker = move |graph: &mut Graph, key: &str, tokenizer| {
            let app = app.clone();
            let ready = ready.clone();
            let task = graph.task(key, move |ctx| {
                app.clone().work(ctx, tokenizer, ready.clone())
            });
            graph.weight(task, if key == "header" { 50 } else { 5 });
            if let Some(parent) = tokenizer {
                graph.depends_on(task, parent);
            }
            task
        };
        let header = (self.initial() && !self.prior.contains_key("header"))
            .then(|| worker(&mut graph, "header", None));
        let app = self.clone();
        let planner = graph.task("plan", move |ctx| app.clone().discover(ctx));
        graph.weight(planner, 10);
        let app = self.clone();
        let children = graph.expand("reader", planner, move |ids, graph| {
            let mut tokenizer = None;
            for key in ids.iter().filter(|key| !app.prior.contains_key(*key)) {
                let task = worker(graph, key, if key == "T-6" { tokenizer } else { None });
                if key == "T-3" {
                    tokenizer = Some(task);
                }
            }
            Ok(())
        });
        let app = self.clone();
        let merged = graph.task("merge", move |ctx| {
            let app = app.clone();
            async move { app.merge(&ctx.output(planner)?[..], ctx.output(children)?.as_ref()) }
        });
        graph
            .depends_on(merged, planner)
            .depends_on(merged, children);
        if let Some(task) = header {
            graph.depends_on(merged, task);
        }
        let app = self.clone();
        let check = graph.task("verify", move |ctx| app.clone().verify(ctx, merged));
        graph.depends_on(check, merged).weight(check, 100);
        session.plan(&graph).await?;
        let run = session.start(&graph).await?;
        if !self.initial() {
            return Ok(Some(run.result().await?.output(check)?.to_string()));
        }

        let mut header_done = header.is_none();
        let mut draft = None;
        let mut reason = None;
        while !header_done || draft.is_none() || reason.is_none() {
            tokio::select! {
                result = run.result() => {
                    result?;
                    return Err(Error::Callback("missing replan".into()));
                }
                Some(event) = events.recv() => match event {
                    Ready::Header => header_done = true,
                    Ready::Reason(value) => reason = Some(value),
                    Ready::Draft(lease) => draft = Some(lease),
                }
            }
        }
        run.cancel().await?;
        assert!(matches!(run.result().await, Err(Error::Cancelled)));
        session.use_lease(&draft.unwrap()).release().await?;
        self.db.query(
            "INSERT INTO receipts VALUES ('T-2', 'drained'), ('reason', ?)",
            json!([reason]),
        )?;
        Ok(None)
    }

    async fn prepare(
        self: &Arc<Self>,
        expected: &str,
        verified: &str,
        grants: Arc<Mutex<Vec<String>>>,
    ) -> Result<Option<String>> {
        if let Some(head) = self.prior.get(verified) {
            return Ok(Some(head.clone()));
        }
        if self.git(&["rev-parse", BRANCH])? != expected {
            return Err(Error::Callback("stale integration ref".into()));
        }
        if self.prior.contains_key("spent") && !self.prior.contains_key("header") {
            return Err(Error::Callback("unsettled header repair".into()));
        }
        if !self.initial()
            && (!self.prior.contains_key("header")
                || self.prior["T-2"] != "drained"
                || self.prior["spent"] != "1")
        {
            return Err(Error::Callback("incomplete migration receipts".into()));
        }
        if self.undo && !self.prior.contains_key("undo") {
            self.record("undo", self.pin())?;
        }
        let policy = Policy {
            root: self.root.join("branches"),
            writable: true,
            tool: Some(std::fs::canonicalize("tests/fixtures/acp_peer.py")?),
            inputs: ["source", "attachment"]
                .map(|key| (key.into(), self.root.join(key)))
                .into(),
            ..Policy::default()
        };
        let session = Session::builder()
            .repository(self.root.join("repo"))
            .policy(policy)
            .lane("default", 2)
            .on_before_attempt(move |attempt| {
                grants.lock().unwrap().push(attempt.task);
                async { Ok(()) }
            })
            .open()
            .await?;
        let result = self.migrate(&session).await;
        session.close().await?;
        let head = result?;
        if let Some(head) = &head {
            self.git(&["update-ref", &format!("refs/migration/{verified}"), head])?;
            self.record(verified, head)?;
        }
        Ok(head)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let root = PathBuf::from(&args[1]);
    let db = Ledger::new(root.join("migration.db"));
    let mut prior = BTreeMap::new();
    for row in db.query("SELECT name, value FROM receipts", json!([]))? {
        prior.insert(
            row["name"].as_str().unwrap().to_owned(),
            row["value"].as_str().unwrap().to_owned(),
        );
    }
    let undo = args[2] == "undo" || prior.contains_key("undo");
    let roles = serde_json::from_str(include_str!("../../fixtures/role-schemas.json"))?;
    let app = Arc::new(Migration {
        root,
        db,
        prior,
        roles,
        undo,
    });
    let (expected, verified, integrated) = if undo {
        assert_eq!(app.prior["integrated"], app.prior["verified"]);
        (&app.prior["integrated"], "reverified", "reintegrated")
    } else {
        (&app.prior["base"], "verified", "integrated")
    };
    let grants = Arc::new(Mutex::new(Vec::new()));
    let result = app.prepare(expected, verified, grants.clone()).await;
    println!("{}", json!(*grants.lock().unwrap()));
    let Some(head) = result? else { return Ok(()) };

    // A verified receipt is durable CAS intent, even across a change of SDK.
    if args[3] == "before-cas" {
        std::process::exit(75);
    }
    let current = app.git(&["rev-parse", BRANCH])?;
    if current != head {
        if app.prior.contains_key(integrated) || &current != expected {
            return Err(Error::Callback("stale integration ref".into()));
        }
        app.git(&["update-ref", BRANCH, &head, expected])?;
    }
    if args[3] == "after-cas" {
        std::process::exit(75);
    }
    if !app.prior.contains_key(integrated) {
        app.record(integrated, &head)?;
    }
    Ok(())
}
