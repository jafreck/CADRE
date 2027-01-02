use crate::{Context, Error, Result, Value};
use cadre_runtime as rt;
use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

mod control;
mod scopes;
#[cfg(test)]
mod tests;
use control::Kind;
pub use control::{BranchResult, LoopResult, LoopState};
pub(crate) use scopes::Scopes;

type CallbackFuture = Pin<Box<dyn Future<Output = Result<(Value, Option<rt::Completion>)>> + Send>>;
pub(crate) type Callback = Arc<dyn Fn(Context) -> CallbackFuture + Send + Sync>;

fn callback<T, F, Fut>(run: F) -> Callback
where
    T: Send + Sync + 'static,
    F: Fn(Context) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<T>> + Send + 'static,
{
    Arc::new(move |ctx| {
        let future = run(ctx);
        Box::pin(async move { Ok((Arc::new(future.await?) as Value, None)) })
    })
}

/// A task's identity without its output type, for heterogeneous chains.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct TaskId(u64);

/// A typed reference to one declaration, not to every task sharing its name.
#[derive(Debug)]
pub struct Task<T> {
    id: TaskId,
    output: PhantomData<fn() -> T>,
}

impl<T> Copy for Task<T> {}

impl<T> Clone for Task<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Task<T> {
    pub fn id(self) -> TaskId {
        self.id
    }
}

impl<T> From<Task<T>> for TaskId {
    fn from(task: Task<T>) -> Self {
        task.id
    }
}

fn typed<T: Send + Sync + 'static>(value: &Value) -> Result<Arc<T>> {
    value.clone().downcast().map_err(|_| {
        Error::Graph(format!(
            "expected an output of type {}",
            std::any::type_name::<T>()
        ))
    })
}

/// The outputs visible to a callback or returned by a completed graph.
#[derive(Clone, Debug, Default)]
pub struct Outputs(BTreeMap<String, (TaskId, Value)>);

impl Outputs {
    pub fn output<T: Send + Sync + 'static>(&self, task: Task<T>) -> Result<Arc<T>> {
        let (_, value) = self
            .0
            .values()
            .find(|(id, _)| *id == task.id)
            .ok_or_else(|| Error::Graph("task has no output in this view".into()))?;
        typed(value)
    }

    /// Look up a dynamically declared child by its local name.
    pub fn get<T: Send + Sync + 'static>(&self, name: &str) -> Result<Arc<T>> {
        let (_, value) = self
            .0
            .get(name)
            .ok_or_else(|| Error::Graph(format!("no output for {name} in this view")))?;
        typed(value)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Clone)]
struct Node {
    id: TaskId,
    definition: rt::Task,
    dependencies: Vec<TaskId>,
    kind: Kind,
}

/// Reusable declarations. Each run owns its own dynamic scopes and results.
#[derive(Clone, Default)]
pub struct Graph {
    nodes: Vec<Node>,
    repairs: Vec<(rt::VerificationLoop, Callback)>,
    error: Option<String>,
}

impl Graph {
    pub fn new() -> Self {
        Self::default()
    }

    fn add<T>(&mut self, name: String, kind: Kind, dependencies: Vec<TaskId>) -> Task<T> {
        // Graph clones keep their handles, even if they later diverge.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = TaskId(NEXT.fetch_add(1, Ordering::Relaxed));
        self.nodes.push(Node {
            id,
            definition: rt::Task {
                id: name,
                dependencies: vec![],
                expand: matches!(kind, Kind::Expand { .. }),
                scoped: matches!(
                    kind,
                    Kind::Expand {
                        gather: Some(_),
                        ..
                    }
                ),
                control: None,
                lane: "default".into(),
                weight: 1,
                output_schema: None,
                retry: None,
            },
            dependencies,
            kind,
        });
        Task {
            id,
            output: PhantomData,
        }
    }

    pub fn task<T, F, Fut>(&mut self, id: impl Into<String>, run: F) -> Task<T>
    where
        T: Send + Sync + 'static,
        F: Fn(Context) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.add(id.into(), Kind::Callback(callback(run)), vec![])
    }

    fn node_mut(&mut self, id: TaskId) -> Option<&mut Node> {
        // Nodes are appended in monotonically increasing TaskId order, even after cloning.
        match self.nodes.binary_search_by_key(&id, |n| n.id) {
            Ok(index) => Some(&mut self.nodes[index]),
            Err(_) => {
                self.error = Some("target task belongs to a different graph".into());
                None
            }
        }
    }

    pub fn depends_on<T, D>(&mut self, target: Task<T>, dependency: Task<D>) -> &mut Self {
        self.edge(target.id, dependency.id);
        self
    }

    fn edge(&mut self, target: TaskId, dependency: TaskId) {
        if let Some(node) = self.node_mut(target)
            && !node.dependencies.contains(&dependency)
        {
            node.dependencies.push(dependency);
        }
    }

    /// Add an edge between consecutive tasks, preserving any existing dependencies.
    /// For unlike output types pass `[a.id(), b.id(), c.id()]`.
    pub fn chain(&mut self, tasks: impl IntoIterator<Item = impl Into<TaskId>>) -> &mut Self {
        let mut previous = None;
        for task in tasks {
            let id = task.into();
            if let Some(dependency) = previous {
                self.edge(id, dependency);
            }
            previous = Some(id);
        }
        self
    }

    pub fn lane<T>(&mut self, task: Task<T>, name: impl Into<String>) -> &mut Self {
        if let Some(node) = self.node_mut(task.id) {
            node.definition.lane = name.into();
        }
        self
    }

    pub fn weight<T>(&mut self, task: Task<T>, weight: u32) -> &mut Self {
        if let Some(node) = self.node_mut(task.id) {
            node.definition.weight = weight;
        }
        self
    }

    pub fn retry<T>(&mut self, task: Task<T>, policy: rt::RetryPolicy) -> &mut Self {
        if let Some(node) = self.node_mut(task.id) {
            node.definition.retry = Some(policy);
        }
        self
    }

    /// Validate the serialized output while retaining the native value for consumers.
    pub fn output_schema<T>(&mut self, task: Task<T>, schema: serde_json::Value) -> &mut Self
    where
        T: serde::Serialize + Send + Sync + 'static,
    {
        if let Some(node) = self.node_mut(task.id) {
            if node.definition.output_schema.is_none()
                && let Kind::Callback(run) = &mut node.kind
            {
                let native = run.clone();
                *run = Arc::new(move |ctx| {
                    let future = native(ctx);
                    Box::pin(async move {
                        let (output, _) = future.await?;
                        let value = serde_json::to_value(typed::<T>(&output)?.as_ref())?;
                        Ok((output, Some(rt::Completion { value })))
                    })
                });
            }
            node.definition.output_schema = Some(rt::schema::Schema(schema));
        }
        self
    }

    /// Repair failed verification checks before a fresh attempt of the body.
    pub fn verify<T, F, Fut>(
        &mut self,
        body: Task<T>,
        repair_id: impl Into<String>,
        max_iterations: u32,
        repair: F,
    ) -> &mut Self
    where
        F: Fn(Context) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        if let Some(node) = self.node_mut(body.id) {
            let policy = rt::VerificationLoop {
                body: node.definition.id.clone(),
                repair: repair_id.into(),
                repair_lane: None,
                max_iterations,
            };
            self.repairs.push((policy, callback(repair)));
        }
        self
    }

    /// Override the body lane for the repair registered by `verify`.
    pub fn repair_lane<T>(&mut self, body: Task<T>, name: impl Into<String>) -> &mut Self {
        if let Some(node) = self.node_mut(body.id) {
            let id = node.definition.id.clone();
            if let Some((policy, _)) = self.repairs.iter_mut().find(|(p, _)| p.body == id) {
                policy.repair_lane = Some(name.into());
            } else {
                self.error = Some("register verification before selecting its repair lane".into());
            }
        }
        self
    }

    pub(crate) fn lower(&self) -> Result<(Vec<rt::Task>, Vec<rt::VerificationLoop>)> {
        let tasks = self.lower_with(&BTreeMap::new())?;
        let loops = self
            .repairs
            .iter()
            .map(|(policy, _)| policy.clone())
            .collect();
        Ok((tasks, loops))
    }

    fn lower_with(&self, imports: &BTreeMap<String, TaskId>) -> Result<Vec<rt::Task>> {
        if let Some(error) = &self.error {
            return Err(Error::Graph(error.clone()));
        }
        let names: BTreeMap<_, _> = self
            .nodes
            .iter()
            .map(|n| (n.id, &n.definition.id))
            .chain(imports.iter().map(|(name, id)| (*id, name)))
            .collect();
        self.nodes
            .iter()
            .map(|node| {
                let mut task = node.definition.clone();
                task.control = node.kind.control();
                task.dependencies = node
                    .dependencies
                    .iter()
                    .map(|id| {
                        names.get(id).copied().cloned().ok_or_else(|| {
                            Error::Graph(format!("unknown dependency for {}", task.id))
                        })
                    })
                    .collect::<Result<_>>()?;
                Ok(task)
            })
            .collect()
    }
}
