use super::{BranchResult, Callback, Graph, Kind, LoopResult, LoopState, Node, Outputs, TaskId};
use crate::{Error, Result, Value};
use cadre_runtime::{Action, Bindings, Decision, Task};
use std::collections::BTreeMap;
use std::sync::Arc;

type Values = BTreeMap<u32, Value>;

fn value(values: &Values, reference: u32) -> Result<Value> {
    values
        .get(&reference)
        .cloned()
        .ok_or_else(|| Error::Graph(format!("unknown output reference {reference}")))
}

struct Scoped {
    node: Node,
    child_scope: u32,
    selected: Option<String>,
    iterations: Vec<Outputs>,
}

#[derive(Default)]
struct Scope {
    ids: BTreeMap<String, TaskId>,
    nodes: BTreeMap<String, Scoped>,
}

impl Scope {
    fn register(&mut self, nodes: impl IntoIterator<Item = Node>) {
        for node in nodes {
            let name = node.definition.id.clone();
            self.ids.insert(name.clone(), node.id);
            self.nodes.insert(
                name,
                Scoped {
                    node,
                    child_scope: 0,
                    selected: None,
                    iterations: Vec::new(),
                },
            );
        }
    }

    fn node(&self, name: &str) -> Result<&Scoped> {
        self.nodes
            .get(name)
            .ok_or_else(|| Error::Graph(format!("unknown task {name}")))
    }

    fn source(&self, node: &Node) -> Result<&str> {
        self.ids
            .iter()
            .find(|(_, id)| Some(*id) == node.dependencies.first())
            .map(|(name, _)| name.as_str())
            .ok_or_else(|| Error::Graph("unknown expansion source".into()))
    }
}

pub(crate) struct Scopes {
    scopes: BTreeMap<u32, Scope>,
    repairs: BTreeMap<String, Callback>,
}

impl Scopes {
    pub(crate) fn new(graph: &Graph) -> Self {
        let mut root = Scope::default();
        root.register(graph.nodes.iter().cloned());
        Self {
            scopes: BTreeMap::from([(0, root)]),
            repairs: graph
                .repairs
                .iter()
                .map(|(policy, run)| (policy.repair.clone(), run.clone()))
                .collect(),
        }
    }

    fn scope(&self, scope: u32) -> Result<&Scope> {
        self.scopes
            .get(&scope)
            .ok_or_else(|| Error::Graph(format!("unknown scope {scope}")))
    }

    fn entry_mut(&mut self, scope: u32, name: &str) -> Result<&mut Scoped> {
        self.scopes
            .get_mut(&scope)
            .and_then(|s| s.nodes.get_mut(name))
            .ok_or_else(|| Error::Graph(format!("unknown builder {name}")))
    }

    pub(crate) fn callback(&self, scope: u32, name: &str) -> Result<Callback> {
        if scope == 0
            && let Some(run) = self.repairs.get(name)
        {
            return Ok(run.clone());
        }
        match &self.scope(scope)?.node(name)?.node.kind {
            Kind::Callback(run) => Ok(run.clone()),
            _ => Err(Error::Graph(format!("expected a callback for {name}"))),
        }
    }

    pub(crate) fn view(&self, scope: u32, bindings: &Bindings, values: &Values) -> Result<Outputs> {
        let scope = self.scope(scope)?;
        let mut outputs = Outputs::default();
        for (name, reference) in bindings {
            let id = scope
                .ids
                .get(name)
                .ok_or_else(|| Error::Graph(format!("unknown output {name}")))?;
            outputs
                .0
                .insert(name.clone(), (*id, value(values, *reference)?));
        }
        Ok(outputs)
    }

    pub(crate) fn build(
        &mut self,
        event: &Action,
        values: &Values,
        causes: &mut BTreeMap<u32, Error>,
    ) -> Result<(Option<Decision>, Vec<Task>)> {
        let mut children = Graph::new();
        let mut imports = BTreeMap::new();
        let (target, decision) = match event {
            Action::Build {
                expansion,
                source,
                scope,
                child_scope,
            } => {
                let parent = scope.unwrap_or(0);
                let scope = self.scope(parent)?;
                let node = &scope.node(expansion)?.node;
                let Kind::Expand { build, .. } = &node.kind else {
                    return Err(Error::Graph("expected an expansion".into()));
                };
                let name = scope.source(node)?;
                imports.insert(name.to_owned(), scope.ids[name]);
                build(value(values, *source)?, name, &mut children)?;
                let target = child_scope.unwrap_or(parent);
                self.entry_mut(parent, expansion)?.child_scope = target;
                (target, None)
            }
            Action::Decide {
                task,
                scope,
                child_scope,
                bindings,
                previous,
                iteration,
                failure,
                at_limit,
            } => {
                let outputs = self.view(*scope, bindings, values)?;
                for (name, (id, _)) in &outputs.0 {
                    imports.insert(name.clone(), *id);
                }
                let last_scope = self.scope(*scope)?.node(task)?.child_scope;
                let previous = previous
                    .as_ref()
                    .map(|refs| self.view(last_scope, refs, values))
                    .transpose()?;
                if last_scope != 0 {
                    self.scopes.remove(&last_scope);
                }
                let entry = self.entry_mut(*scope, task)?;
                entry.child_scope = *child_scope;
                let decision = match &entry.node.kind {
                    Kind::Branch { select, cases } => {
                        entry.selected = select(&outputs)?;
                        if let Some(case) = &entry.selected {
                            children = cases
                                .get(case)
                                .ok_or_else(|| Error::Graph(format!("unknown branch case {case}")))?
                                .clone();
                            Decision::Run
                        } else {
                            Decision::Skip
                        }
                    }
                    Kind::Loop(options) if failure.is_some() => {
                        let recover = options
                            .recover
                            .as_ref()
                            .filter(|_| !at_limit)
                            .ok_or_else(|| Error::Graph("unexpected recovery request".into()))?;
                        let cause = failure
                            .and_then(|id| causes.remove(&id))
                            .unwrap_or_else(|| Error::Callback("loop body failed".into()));
                        let mut name = "recover".to_owned();
                        let mut i = 1;
                        while bindings.contains_key(&name) {
                            name = format!("recover{i}");
                            i += 1;
                        }
                        children.add::<()>(
                            name,
                            Kind::Callback(recover(cause)),
                            entry.node.dependencies.clone(),
                        );
                        Decision::Recover
                    }
                    Kind::Loop(options) => {
                        let completed = previous.is_some();
                        entry.iterations.extend(previous);
                        let state = LoopState {
                            iteration: *iteration,
                            previous: entry.iterations.last(),
                            outputs: &outputs,
                        };
                        options.decide(state, completed, *at_limit, &mut children)?
                    }
                    _ => return Err(Error::Graph("expected a control task".into())),
                };
                (*child_scope, Some(decision))
            }
            _ => return Err(Error::Graph("expected a build or decision".into())),
        };
        if !children.repairs.is_empty() {
            return Err(Error::Graph("verification requires a root task".into()));
        }
        let tasks = children.lower_with(&imports)?;
        let scope = self.scopes.entry(target).or_default();
        scope.ids.extend(imports);
        scope.register(children.nodes);
        Ok((decision, tasks))
    }

    pub(crate) fn assemble(&self, event: &Action, values: &Values) -> Result<Value> {
        match event {
            Action::Assemble {
                expansion,
                scope,
                entries,
                ..
            } => {
                let parent = scope.unwrap_or(0);
                let scope = self.scope(parent)?;
                let entry = scope.node(expansion)?;
                match &entry.node.kind {
                    Kind::Expand {
                        gather: Some(gather),
                        ..
                    } => gather(
                        self.view(entry.child_scope, entries, values)?,
                        scope.source(&entry.node)?,
                    ),
                    Kind::Expand { gather: None, .. } => {
                        Ok(Arc::new(self.view(parent, entries, values)?))
                    }
                    _ => Err(Error::Graph("expected an expansion".into())),
                }
            }
            Action::Resolved {
                task,
                scope,
                entries,
                reason,
                ..
            } => {
                let entry = self.scope(*scope)?.node(task)?;
                match &entry.node.kind {
                    Kind::Branch { .. } => Ok(Arc::new(BranchResult {
                        selected: entry.selected.clone(),
                        outputs: self.view(entry.child_scope, entries, values)?,
                    })),
                    Kind::Loop(_) => Ok(Arc::new(LoopResult {
                        iterations: entry.iterations.clone(),
                        reason: *reason,
                    })),
                    _ => Err(Error::Graph("expected a control task".into())),
                }
            }
            _ => Err(Error::Graph("expected an assembly or resolution".into())),
        }
    }
}
