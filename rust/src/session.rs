use crate::{
    AttemptStatus, CheckFailure, Error, Graph, GraphPlan, Outputs, Result, Retry, Task, Value,
    driver::Driver,
};
use cadre_runtime::{
    execution::Policy,
    session::{Command, Engine, Response},
    workspace::Operation,
};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    task::JoinHandle,
};

/// One grant of a callback. Retries and repairs have distinct invocation IDs.
#[derive(Clone, Debug)]
pub struct Attempt {
    pub handle_id: u32,
    pub invocation: u32,
    pub task: String,
    pub callback: String,
    pub parent_expansion: Option<String>,
    pub scope: u32,
    pub iteration: u32,
    pub retry: Option<Retry>,
    pub(crate) context: Option<Value>,
}

impl Attempt {
    pub fn context<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.context.as_ref()?.downcast_ref()
    }
}

/// A validated attempt awaiting the application's acknowledgement.
#[derive(Clone, Debug)]
pub struct CompletedAttempt {
    pub attempt: Attempt,
    pub(crate) value: Option<Value>,
}

impl CompletedAttempt {
    /// Repairs have no output. Returns `None` also for a mismatched type.
    pub fn output<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.value.as_ref()?.downcast_ref()
    }
}

#[derive(Clone, Debug)]
pub struct SettledAttempt {
    pub attempt: Attempt,
    pub status: AttemptStatus,
    pub message: Option<String>,
}

/// Invocation-scoped operations, attempt metadata, and declared inputs.
pub struct Context {
    pub(crate) client: Client,
    pub(crate) agent_failure: crate::operations::AgentFailure,
    pub(crate) attempt: Attempt,
    pub(crate) inputs: Outputs,
    pub(crate) failures: Vec<CheckFailure>,
}

impl Context {
    pub fn attempt(&self) -> &Attempt {
        &self.attempt
    }

    pub fn failures(&self) -> &[CheckFailure] {
        &self.failures
    }

    pub fn output<T: Send + Sync + 'static>(&self, task: Task<T>) -> Result<Arc<T>> {
        self.inputs.output(task)
    }
}

/// Options for one execution of a reusable graph.
#[derive(Default, Clone)]
pub struct RunOptions {
    pub(crate) priority: i32,
    pub(crate) context: Option<Value>,
}

impl RunOptions {
    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    pub fn context<T: Send + Sync + 'static>(mut self, context: T) -> Self {
        self.context = Some(Arc::new(context));
        self
    }
}

type Hook<T> = Arc<dyn Fn(T) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send + Sync>;

#[derive(Default)]
pub(crate) struct Hooks {
    pub before: Option<Hook<Attempt>>,
    pub completed: Option<Hook<CompletedAttempt>>,
    pub settled: Option<Box<dyn Fn(SettledAttempt) + Send + Sync>>,
}

#[derive(Default)]
pub struct SessionBuilder {
    limits: crate::Limits,
    lanes: BTreeMap<String, u32>,
    policy: Option<Policy>,
    repository: Option<PathBuf>,
    hooks: Hooks,
}

impl SessionBuilder {
    pub fn limits(mut self, limits: crate::Limits) -> Self {
        self.limits = limits;
        self
    }

    pub fn lane(mut self, name: impl Into<String>, slots: u32) -> Self {
        self.lanes.insert(name.into(), slots);
        self
    }

    pub fn policy(mut self, policy: Policy) -> Self {
        self.policy = Some(policy);
        self
    }

    pub fn repository(mut self, repository: impl Into<PathBuf>) -> Self {
        self.repository = Some(repository.into());
        self
    }

    /// Approval holds the slot and runs before entering the callback.
    pub fn on_before_attempt<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(Attempt) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.hooks.before = Some(Arc::new(move |a| Box::pin(hook(a))));
        self
    }

    /// A failing acknowledgement prevents the output from being published.
    pub fn on_attempt_completed<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(CompletedAttempt) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.hooks.completed = Some(Arc::new(move |a| Box::pin(hook(a))));
        self
    }

    /// Observe the final decision. Keep this synchronous notification brief.
    pub fn on_attempt_settled(
        mut self,
        hook: impl Fn(SettledAttempt) + Send + Sync + 'static,
    ) -> Self {
        self.hooks.settled = Some(Box::new(hook));
        self
    }

    pub async fn open(self) -> Result<Session> {
        let engine =
            Engine::with_limits(Some(self.lanes), self.policy, self.repository, self.limits)?;
        let (tx, rx) = mpsc::channel(64);
        let (cleanup, abandoned) = mpsc::unbounded_channel();
        let (stop, closing) = oneshot::channel();
        let client = Client {
            tx,
            admissions: Arc::new(Semaphore::new(self.limits.admission_window())),
        };
        let await_completion = self.hooks.completed.is_some();
        let driver = Driver::new(engine, client.clone(), self.hooks, cleanup);
        Ok(Session {
            client,
            stop,
            await_completion,
            task: tokio::spawn(driver.drive(rx, closing, abandoned)),
        })
    }
}

pub(crate) struct Request {
    pub command: Command,
    pub reply: oneshot::Sender<Result<Delivery>>,
    pub start: Option<Box<crate::driver::State>>,
    pub settlement: Option<crate::operations::SettlementHook>,
    pub permit: Option<OwnedSemaphorePermit>,
}

// A cancelled waiter may disappear even after a successful send. Retire the
// resource unless the receiving future actually took ownership of the reply.
pub(crate) struct Delivery {
    pub response: Option<Response>,
    pub cleanup: Option<mpsc::UnboundedSender<Command>>,
}

impl Drop for Delivery {
    fn drop(&mut self) {
        let Some(cleanup) = &self.cleanup else { return };
        let command = match self.response.take() {
            Some(Response::Workspace { workspace }) => Command::Workspace {
                operation: Operation::Release {},
                invocation: None,
                lease_id: Some(workspace.lease_id),
            },
            Some(Response::Started { handle_id }) => Command::Cancel { handle_id },
            _ => return,
        };
        // If the driver has exited, its shutdown already owns the cleanup.
        let _ = cleanup.send(command);
    }
}

#[derive(Clone)]
pub(crate) struct Client {
    tx: mpsc::Sender<Request>,
    admissions: Arc<Semaphore>,
}

impl Client {
    pub(crate) async fn send(
        &self,
        mut command: Command,
        start: Option<Box<crate::driver::State>>,
        settlement: Option<crate::operations::SettlementHook>,
    ) -> Result<Response> {
        let permit = if command.needs_admission() {
            let launches: &mut [_] = match &mut command {
                Command::Agent { launch, .. } | Command::Exec { launch, .. } => {
                    std::slice::from_mut(launch)
                }
                Command::Check { commands, .. } => commands.as_mut_slice(),
                _ => &mut [],
            };
            let acquire = self.admissions.clone().acquire_owned();
            let budget = launches
                .iter()
                .map(|launch| launch.timeout_ms.unwrap_or(30_000));
            let valid = budget.clone().all(|ms| (1..=3_600_000).contains(&ms));
            let permit = if let Some(ms) = budget.min().filter(|_| valid) {
                let timeout = Error::Runtime {
                    code: "TIMED_OUT",
                    message: "timed out before admission",
                };
                let started = tokio::time::Instant::now();
                let permit =
                    tokio::time::timeout(std::time::Duration::from_millis(ms.into()), acquire)
                        .await
                        .map_err(|_| timeout.clone())?;
                let elapsed = started.elapsed().as_millis();
                if elapsed > 0 {
                    if elapsed >= u128::from(ms) {
                        return Err(timeout);
                    }
                    for launch in launches {
                        launch.timeout_ms =
                            Some(launch.timeout_ms.unwrap_or(30_000) - elapsed as u32);
                    }
                }
                permit
            } else {
                acquire.await
            };
            Some(permit.map_err(|_| Error::Closed)?)
        } else {
            None
        };
        let (reply, response) = oneshot::channel();
        self.tx
            .send(Request {
                command,
                reply,
                start,
                settlement,
                permit,
            })
            .await
            .map_err(|_| Error::Closed)?;
        Ok(response
            .await
            .map_err(|_| Error::Closed)??
            .response
            .take()
            .unwrap())
    }

    pub(crate) async fn call(&self, command: Command) -> Result<Response> {
        self.send(command, None, None).await
    }
}

/// An in-process scheduler shared by all runs. Call [`Session::close`] for
/// deterministic cleanup, before shutting down the application's Tokio runtime.
pub struct Session {
    pub(crate) client: Client,
    stop: oneshot::Sender<()>,
    await_completion: bool,
    task: JoinHandle<Result<()>>,
}

impl Session {
    pub fn builder() -> SessionBuilder {
        SessionBuilder::default()
    }

    pub async fn open() -> Result<Self> {
        Self::builder().open().await
    }

    pub async fn plan(&self, graph: &Graph) -> Result<GraphPlan> {
        let Response::Planned { plan } = self
            .client
            .call(Command::Plan {
                tasks: graph.lower()?,
            })
            .await?
        else {
            unreachable!("plan returns a graph plan")
        };
        Ok(plan)
    }

    pub async fn start(&self, graph: &Graph) -> Result<Run> {
        self.start_with(graph, RunOptions::default()).await
    }

    pub async fn start_with(&self, graph: &Graph, options: RunOptions) -> Result<Run> {
        let (done, result) = watch::channel(None);
        let hook_errors = Arc::new(Mutex::new(Vec::new()));
        let state = crate::driver::State::new(graph, options.context, done, hook_errors.clone());
        let command = Command::Start {
            priority: options.priority,
            tasks: graph.lower()?,
            loops: graph.loops(),
            await_completion: self.await_completion,
            observe_attempts: true,
        };
        let Response::Started { handle_id } = self
            .client
            .send(command, Some(Box::new(state)), None)
            .await?
        else {
            unreachable!("start returns a run handle")
        };
        Ok(Run {
            client: self.client.clone(),
            handle_id,
            result,
            hook_errors,
        })
    }

    pub async fn run_slot<T, F, Fut>(&self, callback: F) -> Result<Arc<T>>
    where
        T: Send + Sync + 'static,
        F: Fn(Context) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let mut graph = Graph::new();
        let slot = graph.task("slot", callback);
        self.start(&graph).await?.result().await?.output(slot)
    }

    pub async fn close(self) -> Result<()> {
        let _ = self.stop.send(());
        self.task.await.map_err(Error::application)?
    }
}

/// A handle to one execution. Dropping a handle does not cancel the run.
#[derive(Clone)]
pub struct Run {
    client: Client,
    handle_id: u32,
    result: watch::Receiver<Option<Result<Outputs>>>,
    hook_errors: Arc<Mutex<Vec<Error>>>,
}

impl Run {
    pub fn id(&self) -> u32 {
        self.handle_id
    }

    pub async fn pause(&self) -> Result<()> {
        self.client
            .call(Command::Pause {
                handle_id: self.handle_id,
            })
            .await?;
        Ok(())
    }

    pub async fn resume(&self) -> Result<()> {
        self.client
            .call(Command::Resume {
                handle_id: self.handle_id,
            })
            .await?;
        Ok(())
    }

    /// Request cancellation. Await [`Run::result`] to wait for settlement.
    pub async fn cancel(&self) -> Result<()> {
        self.client
            .call(Command::Cancel {
                handle_id: self.handle_id,
            })
            .await?;
        Ok(())
    }

    pub fn hook_errors(&self) -> Vec<Error> {
        self.hook_errors.lock().unwrap().clone()
    }

    pub async fn result(&self) -> Result<Outputs> {
        let mut result = self.result.clone();
        result
            .wait_for(Option::is_some)
            .await
            .map_err(|_| Error::Closed)?
            .as_ref()
            .unwrap()
            .clone()
    }
}
