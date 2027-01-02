use super::{Callback, Graph, Outputs, Task, Value, callback, typed};
use crate::{Context, Error, Result};
use cadre_runtime as rt;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

pub struct BranchResult {
    pub selected: Option<String>,
    pub outputs: Outputs,
}

pub struct LoopResult {
    /// Only successful body iterations contribute outputs.
    pub iterations: Vec<Outputs>,
    pub reason: rt::Reason,
}

pub struct LoopState<'a> {
    pub iteration: u32,
    pub previous: Option<&'a Outputs>,
    pub outputs: &'a Outputs,
}

type Builder = Arc<dyn Fn(Value, &str, &mut Graph) -> Result<()> + Send + Sync>;
type Gather = Arc<dyn Fn(Outputs, &str) -> Result<Value> + Send + Sync>;
type Selector = Arc<dyn Fn(&Outputs) -> Result<Option<String>> + Send + Sync>;
type Body = Arc<dyn Fn(&LoopState, &mut Graph) -> Result<()> + Send + Sync>;
type Predicate = Arc<dyn Fn(&LoopState) -> Result<bool> + Send + Sync>;
type Recovery = Arc<dyn Fn(Error) -> Callback + Send + Sync>;

#[derive(Clone)]
pub(super) enum Kind {
    Callback(Callback),
    Expand {
        build: Builder,
        gather: Option<Gather>,
    },
    Branch {
        select: Selector,
        cases: BTreeMap<String, Graph>,
    },
    Loop(Loop),
}

#[derive(Clone)]
pub(super) struct Loop {
    max_iterations: u32,
    require_convergence: bool,
    body: Body,
    until: Predicate,
    condition: Option<Predicate>,
    pub(super) recover: Option<Recovery>,
}

impl Loop {
    pub(super) fn decide(
        &self,
        state: LoopState,
        completed: bool,
        at_limit: bool,
        children: &mut Graph,
    ) -> Result<rt::Decision> {
        if completed
            && (self.until)(&LoopState {
                iteration: state.iteration - 1,
                ..state
            })?
        {
            return Ok(rt::Decision::Until);
        }
        if at_limit {
            return Ok(rt::Decision::Exhausted);
        }
        if let Some(test) = &self.condition
            && !test(&state)?
        {
            return Ok(rt::Decision::While);
        }
        (self.body)(&state, children)?;
        Ok(rt::Decision::Run)
    }
}

impl Kind {
    pub(super) fn control(&self) -> Option<rt::Control> {
        match self {
            Self::Branch { .. } => Some(rt::Control::Branch),
            Self::Loop(options) => Some(rt::Control::Loop {
                max_iterations: options.max_iterations,
                require_convergence: options.require_convergence,
                recover: options.recover.is_some(),
            }),
            _ => None,
        }
    }
}

fn map_key(source: &str, index: usize) -> String {
    let key = index.to_string();
    if key == source {
        format!("i{key}")
    } else {
        key
    }
}

impl Graph {
    /// Construct a child graph after its manifest is available. Children may
    /// depend on that manifest or one another, and share the enclosing namespace.
    pub fn expand<S, F>(
        &mut self,
        id: impl Into<String>,
        source: Task<S>,
        build: F,
    ) -> Task<Outputs>
    where
        S: Send + Sync + 'static,
        F: Fn(Arc<S>, &mut Graph) -> Result<()> + Send + Sync + 'static,
    {
        let build =
            Arc::new(move |value: Value, _: &str, graph: &mut Graph| build(typed(&value)?, graph));
        self.add(
            id.into(),
            Kind::Expand {
                build,
                gather: None,
            },
            vec![source.id],
        )
    }

    /// Apply a callback per item in a fresh scope and collect results in input order.
    /// The callback borrows the item to construct its owned future.
    pub fn map<S, T, F, Fut>(
        &mut self,
        id: impl Into<String>,
        source: Task<Vec<S>>,
        apply: F,
    ) -> Task<Vec<Arc<T>>>
    where
        S: Send + Sync + 'static,
        T: Send + Sync + 'static,
        F: Fn(&S, usize, Context) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let apply = Arc::new(apply);
        let build = Arc::new(move |value: Value, name: &str, children: &mut Graph| {
            let items = typed::<Vec<S>>(&value)?;
            for index in 0..items.len() {
                let items = items.clone();
                let apply = apply.clone();
                children.add::<T>(
                    map_key(name, index),
                    Kind::Callback(callback(move |ctx| apply(&items[index], index, ctx))),
                    vec![source.id],
                );
            }
            Ok(())
        });
        let gather = Arc::new(|outputs: Outputs, name: &str| {
            let items = (0..outputs.len())
                .map(|i| outputs.get::<T>(&map_key(name, i)))
                .collect::<Result<Vec<_>>>()?;
            Ok(Arc::new(items) as Value)
        });
        self.add(
            id.into(),
            Kind::Expand {
                build,
                gather: Some(gather),
            },
            vec![source.id],
        )
    }

    /// Select one case, or skip all cases with `Ok(None)`.
    pub fn branch<F>(
        &mut self,
        id: impl Into<String>,
        select: F,
        cases: impl IntoIterator<Item = (impl Into<String>, Graph)>,
    ) -> Task<BranchResult>
    where
        F: Fn(&Outputs) -> Result<Option<String>> + Send + Sync + 'static,
    {
        let mut choices = BTreeMap::new();
        for (name, graph) in cases {
            if choices.insert(name.into(), graph).is_some() {
                self.error = Some("duplicate branch case".into());
            }
        }
        self.add(
            id.into(),
            Kind::Branch {
                select: Arc::new(select),
                cases: choices,
            },
            vec![],
        )
    }

    /// Build a fresh body for each round. The postcondition sees that round's
    /// outputs as `previous`, even on the final permitted iteration.
    pub fn loop_until<B, P>(
        &mut self,
        id: impl Into<String>,
        max_iterations: u32,
        body: B,
        until: P,
    ) -> Task<LoopResult>
    where
        B: Fn(&LoopState, &mut Graph) -> Result<()> + Send + Sync + 'static,
        P: Fn(&LoopState) -> Result<bool> + Send + Sync + 'static,
    {
        self.add(
            id.into(),
            Kind::Loop(Loop {
                max_iterations,
                require_convergence: false,
                body: Arc::new(body),
                until: Arc::new(until),
                condition: None,
                recover: None,
            }),
            vec![],
        )
    }

    fn loop_mut(&mut self, task: Task<LoopResult>) -> Option<&mut Loop> {
        if let Some(node) = self.nodes.iter_mut().find(|n| n.id == task.id)
            && let Kind::Loop(options) = &mut node.kind
        {
            return Some(options);
        }
        self.error = Some("expected a loop task in this graph".into());
        None
    }

    pub fn require_convergence(&mut self, task: Task<LoopResult>, required: bool) -> &mut Self {
        if let Some(options) = self.loop_mut(task) {
            options.require_convergence = required;
        }
        self
    }

    /// Stop before building a body if the precondition returns false.
    pub fn while_condition<P>(&mut self, task: Task<LoopResult>, predicate: P) -> &mut Self
    where
        P: Fn(&LoopState) -> Result<bool> + Send + Sync + 'static,
    {
        if let Some(options) = self.loop_mut(task) {
            options.condition = Some(Arc::new(predicate));
        }
        self
    }

    /// Run a recovery callback for a failed round when another round is allowed.
    pub fn recover<F, Fut>(&mut self, task: Task<LoopResult>, run: F) -> &mut Self
    where
        F: Fn(Context, Error) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        if let Some(options) = self.loop_mut(task) {
            let run = Arc::new(run);
            options.recover = Some(Arc::new(move |error| {
                let run = run.clone();
                callback(move |ctx| run(ctx, error.clone()))
            }));
        }
        self
    }
}
