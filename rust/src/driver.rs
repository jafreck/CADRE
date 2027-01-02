//! The engine owns scheduling. This task owns application values and dispatches
//! callbacks separately so they can await operations on the same session.
use crate::{
    Attempt, Client, CompletedAttempt, Context, Delivery, Error, Graph, Hooks, Outputs, Request,
    Result, SettledAttempt, Value, graph::Scopes,
};
use cadre_runtime::{
    Action, AttemptStatus, Completion, CompletionMode, Outcome,
    session::{Command, Engine, Event, Response},
    workspace::Operation,
};
use std::{
    collections::{BTreeMap, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
};

pub(crate) struct State {
    scopes: Scopes,
    context: Option<Value>,
    done: watch::Sender<Option<Result<Outputs>>>,
    hook_errors: Arc<Mutex<Vec<Error>>>,
    values: BTreeMap<u32, Value>,
    causes: BTreeMap<u32, Error>,
    builder_error: Option<Error>,
    attempts: BTreeMap<u32, Attempt>,
}

impl State {
    pub fn new(
        graph: &Graph,
        context: Option<Value>,
        done: watch::Sender<Option<Result<Outputs>>>,
        hook_errors: Arc<Mutex<Vec<Error>>>,
    ) -> Self {
        Self {
            scopes: Scopes::new(graph),
            context,
            done,
            hook_errors,
            values: BTreeMap::new(),
            causes: BTreeMap::new(),
            builder_error: None,
            attempts: BTreeMap::new(),
        }
    }

    fn finish(mut self, outcome: Outcome) {
        let result = match outcome {
            Outcome::Completed { outputs } => self.scopes.view(0, &outputs, &self.values),
            Outcome::Cancelled => Err(Error::Cancelled),
            Outcome::Failed {
                invocation,
                builder,
                message,
            } => Err(invocation
                .and_then(|i| self.causes.remove(&i))
                .or_else(|| builder.and(self.builder_error))
                .unwrap_or(Error::Callback(message))),
        };
        self.done.send_replace(Some(result));
    }

    fn build(&mut self, handle_id: u32, event: Action) -> Command {
        let built = catch_unwind(AssertUnwindSafe(|| self.scopes.build(&event, &self.values)))
            .unwrap_or_else(|_| Err(Error::Callback("Graph builder panicked".into())));
        let (decision, tasks, error) = match built {
            Ok((decision, tasks)) => (decision, tasks, None),
            Err(error) => {
                let message = error.to_string();
                self.builder_error = Some(error);
                (None, vec![], Some(message))
            }
        };
        let (expansion, child_scope) = match event {
            Action::Build {
                expansion,
                scope,
                child_scope,
                ..
            } => (expansion, child_scope.or(scope).unwrap_or(0)),
            Action::Decide {
                task, child_scope, ..
            } => (task, child_scope),
            _ => unreachable!(),
        };
        Command::Built {
            handle_id,
            expansion,
            child_scope,
            decision,
            tasks,
            error,
        }
    }
}

struct Active {
    run: u32,
    abort: AbortHandle,
    phase: Worker,
    settling: usize,
    settlement_error: Option<Error>,
}

enum Worker {
    Callback(crate::operations::AgentFailure),
    Acknowledging,
    Draining,
}

enum Returned {
    ApprovalFailed(Error),
    Callback(Result<(Option<Value>, Option<Completion>)>),
    Acknowledged(Result<()>),
}

struct Pending {
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    reply: oneshot::Sender<Result<Delivery>>,
    acquires: bool,
    stoppable: bool,
    settlement: Option<crate::operations::SettlementHook>,
    invocation: Option<u32>,
}

struct Write {
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
    invocation: Option<u32>,
    reply: oneshot::Sender<Result<Delivery>>,
    result: Result<Delivery>,
}

pub(crate) struct Driver {
    engine: Engine,
    client: Client,
    hooks: Hooks,
    last_id: u32,
    pending: BTreeMap<u32, Pending>,
    cleanup: mpsc::UnboundedSender<Command>,
    runs: BTreeMap<u32, Box<State>>,
    workers: JoinSet<(u32, Returned)>,
    active: BTreeMap<u32, Active>,
    settlements: JoinSet<Result<()>>,
    writes: BTreeMap<tokio::task::Id, Write>,
    orphan_error: Option<Error>,
}

impl Driver {
    pub fn new(
        engine: Engine,
        client: Client,
        hooks: Hooks,
        cleanup: mpsc::UnboundedSender<Command>,
    ) -> Self {
        Self {
            engine,
            client,
            hooks,
            cleanup,
            last_id: 0,
            pending: BTreeMap::new(),
            runs: BTreeMap::new(),
            workers: JoinSet::new(),
            active: BTreeMap::new(),
            settlements: JoinSet::new(),
            writes: BTreeMap::new(),
            orphan_error: None,
        }
    }

    pub async fn drive(
        mut self,
        mut requests: mpsc::Receiver<Request>,
        mut closing: oneshot::Receiver<()>,
        mut abandoned: mpsc::UnboundedReceiver<Command>,
    ) -> Result<()> {
        let result = self
            .serve(&mut requests, &mut closing, &mut abandoned)
            .await;
        requests.close();
        self.workers.abort_all();
        let shutdown = self.engine.shutdown().await;
        if let Err(error) = result {
            for state in self.runs.values() {
                state.done.send_replace(Some(Err(error.clone())));
            }
            return Err(error);
        }
        self.dispatch(shutdown?)
    }

    async fn serve(
        &mut self,
        requests: &mut mpsc::Receiver<Request>,
        closing: &mut oneshot::Receiver<()>,
        abandoned: &mut mpsc::UnboundedReceiver<Command>,
    ) -> Result<()> {
        let mut deadline = None;
        loop {
            if deadline.is_some()
                && self.runs.is_empty()
                && self.writes.is_empty()
                && !self.pending.values().any(|p| p.settlement.is_some())
            {
                return self.orphan_error.take().map_or(Ok(()), Err);
            }
            tokio::select! {
                _ = &mut *closing, if deadline.is_none() => {
                    deadline = Some(tokio::time::Instant::now() + Duration::from_secs(5));
                    for handle_id in self.runs.keys().copied().collect::<Vec<_>>() {
                        let events = self.submit(Command::Cancel { handle_id })?;
                        self.dispatch(events)?;
                    }
                    self.stop_pending(None)?;
                }
                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                    return Err(Error::ShutdownTimeout);
                }
                Some(request) = requests.recv() => {
                    if deadline.is_some() && (request.start.is_some() || request.settlement.is_some()) {
                        let _ = request.reply.send(Err(Error::Closed));
                    } else {
                        self.request(request)?;
                    }
                }
                Some(command) = abandoned.recv() => {
                    let events = self.submit(command)?;
                    self.dispatch(events)?;
                }
                request_id = std::future::poll_fn(|cx| {
                    for (&id, pending) in &mut self.pending {
                        if pending.stoppable && pending.reply.poll_closed(cx).is_ready() {
                            return std::task::Poll::Ready(id);
                        }
                    }
                    std::task::Poll::Pending
                }) => {
                    self.pending.get_mut(&request_id).unwrap().stoppable = false;
                    let events = self.submit(Command::Stop { request_id })?;
                    self.dispatch(events)?;
                }
                events = self.engine.next() => self.dispatch(events?)?,
                Some(joined) = self.settlements.join_next_with_id(), if !self.settlements.is_empty() => {
                    let (id, result) = joined.unwrap_or_else(|error| (error.id(), Err(Error::application(error))));
                    let write = self.writes.remove(&id).unwrap();
                    self.written(write, result)?;
                }
                Some(joined) = self.workers.join_next(), if !self.workers.is_empty() => {
                    let (invocation, returned) = match joined {
                        Ok(result) => result,
                        Err(error) => {
                            // Only an aborted or panicked worker cannot return its invocation.
                            let (&id, active) = self.active.iter().find(|(_, a)| a.abort.id() == error.id()).unwrap();
                            let returned = if matches!(active.phase, Worker::Acknowledging) {
                                Returned::Acknowledged(Err(Error::application(error)))
                            } else if error.is_cancelled() {
                                Returned::Callback(Err(Error::Cancelled))
                            } else {
                                Returned::Callback(Err(Error::application(error)))
                            };
                            (id, returned)
                        }
                    };
                    let active = self.active.get_mut(&invocation).unwrap();
                    if active.settling != 0 {
                        // Cancellation drops the callback, not the admitted call's ledger write.
                        active.phase = Worker::Draining;
                        self.stop_pending(Some(invocation))?;
                        continue;
                    }
                    self.finish_worker(invocation, returned)?;
                }
            }
        }
    }

    fn stop_pending(&mut self, invocation: Option<u32>) -> Result<()> {
        let ids: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, p)| {
                p.invocation == invocation && (invocation.is_some() || p.settlement.is_some())
            })
            .map(|(&id, _)| id)
            .collect();
        for request_id in ids {
            let events = self.submit(Command::Stop { request_id })?;
            self.dispatch(events)?;
        }
        Ok(())
    }

    fn spawn_worker(
        &mut self,
        run: u32,
        invocation: u32,
        phase: Worker,
        worker: impl Future<Output = Returned> + Send + 'static,
    ) {
        let abort = self
            .workers
            .spawn(async move { (invocation, worker.await) });
        self.active.insert(
            invocation,
            Active {
                run,
                abort,
                phase,
                settling: 0,
                settlement_error: None,
            },
        );
    }

    fn finish_worker(&mut self, invocation: u32, returned: Returned) -> Result<()> {
        let mut active = self.active.remove(&invocation).unwrap();
        let returned = active
            .settlement_error
            .take()
            .map_or(returned, Returned::ApprovalFailed);
        let command = self.returned(active, invocation, returned);
        let events = self.submit(command)?;
        self.dispatch(events)
    }

    fn written(&mut self, write: Write, result: Result<()>) -> Result<()> {
        if let Some(invocation) = write.invocation {
            let active = self.active.get_mut(&invocation).unwrap();
            active.settling -= 1;
            if let Err(error) = &result {
                self.runs[&active.run]
                    .hook_errors
                    .lock()
                    .unwrap()
                    .push(error.clone());
                active.settlement_error.get_or_insert(error.clone());
            }
            if matches!(active.phase, Worker::Draining) && active.settling == 0 {
                self.finish_worker(
                    invocation,
                    Returned::Callback(Err(Error::Callback(
                        "Callback returned with unfinished agent settlement".into(),
                    ))),
                )?;
            }
        }
        let failed = result.is_err();
        if let Err(Err(error)) = write.reply.send(result.and(write.result))
            && failed
            && write.invocation.is_none()
        {
            self.orphan_error.get_or_insert(error);
        }
        Ok(())
    }

    fn submit(&mut self, command: Command) -> Result<Vec<Event>> {
        self.last_id = self
            .last_id
            .checked_add(1)
            .ok_or_else(|| Error::Graph("Session request limit reached".into()))?;
        Ok(self.engine.submit(self.last_id, command))
    }

    fn request(&mut self, request: Request) -> Result<()> {
        if request.reply.is_closed()
            && !matches!(
                request.command,
                Command::Workspace {
                    operation: Operation::Release {},
                    ..
                }
            )
        {
            return Ok(());
        }
        let invocation = request.command.owner();
        if let Some(active) = invocation.and_then(|id| self.active.get(&id))
            && (!matches!(active.phase, Worker::Callback(_)) || active.settlement_error.is_some())
        {
            let _ = request.reply.send(Err(Error::Runtime {
                code: "STALE_INVOCATION",
                message: "invocation is no longer accepting operations",
            }));
            return Ok(());
        }
        let mut pending = Pending {
            permit: request.permit,
            reply: request.reply,
            invocation,
            settlement: None,
            acquires: matches!(
                request.command,
                Command::Start { .. }
                    | Command::Workspace {
                        operation: Operation::Checkout { .. } | Operation::Private { .. },
                        ..
                    }
            ),
            stoppable: invocation.is_none()
                && matches!(
                    request.command,
                    Command::Exec { .. } | Command::Agent { .. } | Command::Verify { .. }
                ),
        };
        let events = self.submit(request.command)?;
        // Immediate rejections have no physical operation to settle.
        if events.is_empty() && request.settlement.is_some() {
            pending.settlement = request.settlement;
            pending.stoppable = true;
            if let Some(id) = invocation {
                self.active.get_mut(&id).unwrap().settling += 1;
            }
        }
        if let Some(state) = request.start
            && let Some(Event::Reply {
                result: Ok(Response::Started { handle_id }),
                ..
            }) = events.first()
        {
            self.runs.insert(*handle_id, state);
        }
        self.pending.insert(self.last_id, pending);
        self.dispatch(events)
    }

    fn dispatch(&mut self, events: Vec<Event>) -> Result<()> {
        let mut queue = VecDeque::from(events);
        while let Some(event) = queue.pop_front() {
            match event {
                Event::Reply { id, result } => {
                    if let Some(pending) = self.pending.remove(&id) {
                        let result = result
                            .map(|response| Delivery {
                                response: Some(response),
                                cleanup: pending.acquires.then(|| self.cleanup.clone()),
                            })
                            .map_err(Error::from);
                        if let Some(hook) = pending.settlement {
                            let facts =
                                crate::AgentSettlement::from_reply(pending.invocation, &result);
                            let task = self.settlements.spawn(async move { hook(facts).await });
                            self.writes.insert(
                                task.id(),
                                Write {
                                    _permit: pending.permit,
                                    invocation: pending.invocation,
                                    reply: pending.reply,
                                    result,
                                },
                            );
                        } else {
                            let _ = pending.reply.send(result);
                        }
                    } else {
                        // Internal acknowledgements must succeed or the grant would be stranded.
                        result?;
                    }
                }
                Event::Action {
                    handle_id,
                    event: Action::Finish { outcome },
                } => {
                    self.runs.remove(&handle_id).unwrap().finish(outcome);
                }
                Event::Action { handle_id, event } => {
                    if let Some(command) = self.action(handle_id, event)? {
                        queue.extend(self.submit(command)?);
                    }
                }
            }
        }
        Ok(())
    }

    fn action(&mut self, handle_id: u32, event: Action) -> Result<Option<Command>> {
        let state = self.runs.get_mut(&handle_id).unwrap();
        match event {
            Action::Build { .. } | Action::Decide { .. } => {
                return Ok(Some(state.build(handle_id, event)));
            }
            Action::Assemble { reference, .. } | Action::Resolved { reference, .. } => {
                let value = state.scopes.assemble(&event, &state.values)?;
                state.values.insert(reference, value);
            }
            Action::Invoke {
                task,
                callback,
                recovery,
                scope,
                parent_expansion,
                invocation,
                completion,
                bindings,
                iteration,
                retry,
                failures,
            } => {
                let scope = scope.unwrap_or(0);
                let attempt = Attempt {
                    handle_id,
                    invocation,
                    task,
                    callback,
                    scope,
                    parent_expansion,
                    iteration,
                    retry,
                    context: state.context.clone(),
                };
                let (scope, callback) = if let Some(recovery) = recovery {
                    let cause = state
                        .causes
                        .remove(&recovery.failure)
                        .unwrap_or_else(|| Error::Callback("loop body failed".into()));
                    (
                        recovery.scope,
                        state
                            .scopes
                            .recovery(recovery.scope, &recovery.task, cause)?,
                    )
                } else {
                    (scope, state.scopes.callback(scope, &attempt.callback)?)
                };
                let agent_failure = crate::operations::AgentFailure::default();
                let ctx = Context {
                    client: self.client.clone(),
                    agent_failure: agent_failure.clone(),
                    attempt: attempt.clone(),
                    inputs: state.scopes.view(scope, &bindings, &state.values)?,
                    failures,
                };
                state.attempts.insert(invocation, attempt.clone());
                let before = self.hooks.before.clone();
                self.spawn_worker(
                    handle_id,
                    invocation,
                    Worker::Callback(agent_failure),
                    async move {
                        if let Some(before) = before
                            && let Err(error) = before(attempt).await
                        {
                            return Returned::ApprovalFailed(error);
                        }
                        let result = callback(ctx).await;
                        Returned::Callback(result.map(|(value, output)| match completion {
                            CompletionMode::Ignore => (None, None),
                            CompletionMode::Native => (Some(value), None),
                            CompletionMode::Portable => (Some(value), output),
                        }))
                    },
                );
            }
            Action::AttemptCompleted { invocation } => {
                let hook = self.hooks.completed.clone().unwrap();
                let completed = CompletedAttempt {
                    attempt: state.attempts[&invocation].clone(),
                    value: state.values.get(&invocation).cloned(),
                };
                self.spawn_worker(handle_id, invocation, Worker::Acknowledging, async move {
                    Returned::Acknowledged(hook(completed).await)
                });
            }
            Action::AttemptSettled {
                invocation,
                status,
                message,
            } => {
                if status != AttemptStatus::Failed {
                    state.causes.remove(&invocation);
                }
                if status != AttemptStatus::Success {
                    state.values.remove(&invocation);
                }
                let attempt = state.attempts.remove(&invocation).unwrap();
                if let Some(hook) = &self.hooks.settled {
                    // Observers cannot veto a settled grant. The panic hook reports panics.
                    let _ = catch_unwind(AssertUnwindSafe(|| {
                        hook(SettledAttempt {
                            attempt,
                            status,
                            message,
                        })
                    }));
                }
            }
            Action::Cancel { invocation } => {
                if let Some(active) = self.active.get(&invocation) {
                    active.abort.abort();
                }
            }
            Action::Finish { .. } => unreachable!(),
        }
        Ok(None)
    }

    fn returned(&mut self, active: Active, invocation: u32, returned: Returned) -> Command {
        let handle_id = active.run;
        let state = self.runs.get_mut(&handle_id).unwrap();
        let approval_failed = matches!(returned, Returned::ApprovalFailed(_));
        let result = match returned {
            Returned::Acknowledged(result) => {
                let success = result.is_ok();
                if let Err(error) = result {
                    state.hook_errors.lock().unwrap().push(error.clone());
                    state.causes.insert(invocation, error);
                }
                return Command::Acknowledge {
                    handle_id,
                    invocation,
                    success,
                };
            }
            Returned::ApprovalFailed(error) => Err(error),
            Returned::Callback(result) => result,
        };
        let agent_failure = result.as_ref().is_err_and(
            |error| matches!(active.phase, Worker::Callback(failure) if failure.matches(error)),
        );
        let (output, error) = match result {
            Ok((value, output)) => {
                if let Some(value) = value {
                    state.values.insert(invocation, value);
                }
                (output, None)
            }
            Err(error) => {
                let mut message = error.to_string();
                message.truncate(message.floor_char_boundary(4096));
                state.causes.insert(invocation, error);
                (None, Some(message))
            }
        };
        Command::Respond {
            handle_id,
            invocation,
            agent_failure,
            approval_failed,
            error,
            output,
        }
    }
}
