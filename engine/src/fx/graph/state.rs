// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The mutable side of a namespace graph: registrations, learned calls, ceilings,
//! hosted marks and disconnects. Each change recomputes the views it can reach
//! through the reverse edges, once, then publishes a new immutable snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use iii_fx_policy::{EarnedGrade, FunctionId};
use sha2::{Digest, Sha256};

use super::view::Enc;
use super::{
    FunctionView, GraphError, Namespace, Outcome, OwnItems, Registration, Snapshot, Source,
};

/// What the graph keeps of one registered function.
#[derive(Debug)]
pub(super) struct Node {
    pub(super) owner: String,
    pub(super) live: bool,
    pub(super) grade: EarnedGrade,
    pub(super) ceiling: EarnedGrade,
    pub(super) items: OwnItems,
    /// Local calls the engine learned from this function. Owned by this caller only.
    pub(super) learned: BTreeSet<FunctionId>,
    /// Calls to other namespaces, as evidence of an unknown target.
    pub(super) foreign: BTreeSet<(Namespace, FunctionId)>,
    /// A routed worker target had no representable policy id. No raw legacy ids are retained.
    pub(super) opaque_target: bool,
}

impl Node {
    /// The functions this node calls: its `call` items and its learned calls.
    pub(super) fn targets(&self) -> BTreeSet<FunctionId> {
        self.items.calls.union(&self.learned).cloned().collect()
    }

    /// Everything whose state changes this node's view: its targets and the
    /// `from` of its copies (a copy is proven or not by the presence of `from`).
    pub(super) fn dependencies(&self) -> BTreeSet<FunctionId> {
        let mut deps = self.targets();
        for copy in &self.items.copies {
            deps.insert(copy.from.clone());
            // The guard for a copied call also reads the target's presence and capped grade.
            if let super::Fact::Call(target) = &copy.fact {
                deps.insert(target.clone());
            }
        }
        deps
    }
}

/// The call graph of one namespace. It never reads another namespace.
#[derive(Debug)]
pub struct NamespaceGraph {
    pub(super) namespace: Namespace,
    pub(super) nodes: BTreeMap<FunctionId, Node>,
    /// Functions whose origin is proven to be the engine.
    pub(super) hosted: BTreeSet<FunctionId>,
    /// Dependency to its dependents, for every edge, including edges to functions
    /// the namespace does not hold yet.
    pub(super) reverse: BTreeMap<FunctionId, BTreeSet<FunctionId>>,
    pub(super) views: BTreeMap<FunctionId, Arc<FunctionView>>,
    current: Arc<Snapshot>,
}

impl NamespaceGraph {
    /// An empty graph of `namespace`.
    pub fn new(namespace: Namespace) -> Self {
        let current = Arc::new(Snapshot {
            namespace: namespace.clone(),
            version: String::new(),
            functions: BTreeMap::new(),
            hosted: BTreeSet::new(),
        });
        let mut graph = NamespaceGraph {
            namespace,
            nodes: BTreeMap::new(),
            hosted: BTreeSet::new(),
            reverse: BTreeMap::new(),
            views: BTreeMap::new(),
            current,
        };
        graph.publish();
        graph
    }

    /// The namespace of the graph.
    pub fn namespace(&self) -> &Namespace {
        &self.namespace
    }

    /// The current snapshot. It never changes after it is returned.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.current)
    }

    /// Registers a function, replacing the entry of the same id. The learned and
    /// foreign calls of the replaced function are dropped; the calls of other
    /// callers stay. An engine-hosted registration is ignored by its source mark.
    pub fn register(&mut self, registration: Registration) -> Result<Outcome, GraphError> {
        if registration.source == Source::EngineHosted {
            return Ok(Outcome::Ignored);
        }
        if registration.owner.is_empty() {
            return Err(GraphError::InvalidName {
                kind: "owner",
                value: registration.owner,
            });
        }
        let id = registration.function_id;
        let outcome = if self.nodes.contains_key(&id) {
            Outcome::Replaced
        } else {
            Outcome::Registered
        };
        let node = Node {
            owner: registration.owner,
            live: true,
            grade: registration.grade,
            ceiling: registration.ceiling,
            items: registration.items,
            learned: BTreeSet::new(),
            foreign: BTreeSet::new(),
            opaque_target: false,
        };
        let old = self.deps_of(&id);
        let new = node.dependencies();
        self.set_deps(&id, &old, &new);
        self.nodes.insert(id.clone(), node);
        self.refresh(&BTreeSet::from([id]));
        Ok(outcome)
    }

    /// Changes the ceiling of a function without registering it again.
    pub fn set_ceiling(&mut self, id: &FunctionId, ceiling: EarnedGrade) -> Result<(), GraphError> {
        let node = self
            .nodes
            .get_mut(id)
            .ok_or_else(|| GraphError::UnknownFunction(id.clone()))?;
        node.ceiling = ceiling;
        self.refresh(&BTreeSet::from([id.clone()]));
        Ok(())
    }

    /// Changes the ceiling of every live registration of `owner`, and publishes
    /// once. Registrations of other owners and disconnected ones keep theirs.
    pub fn set_owner_ceiling(&mut self, owner: &str, ceiling: EarnedGrade) {
        let mut changed = BTreeSet::new();
        for (id, node) in self.nodes.iter_mut() {
            if node.live && node.owner == owner && node.ceiling != ceiling {
                node.ceiling = ceiling;
                changed.insert(id.clone());
            }
        }
        if !changed.is_empty() {
            self.refresh(&changed);
        }
    }

    /// Records that `caller` called `callee`. Idempotent: `Ok(false)` when the
    /// edge is already there. The edge is kept even when the call was refused.
    pub fn learn(&mut self, caller: &FunctionId, callee: &FunctionId) -> Result<bool, GraphError> {
        if !self.nodes.contains_key(caller) {
            return Err(GraphError::UnknownFunction(caller.clone()));
        }
        Ok(self.add_learned(caller, callee.clone()))
    }

    /// Records a call seen by the engine, from `caller` of `owner` only. Does
    /// nothing (`false`) when the caller is not live or not of that owner, when
    /// the foreign namespace is invalid, or when the edge is already known.
    /// `None` is a local callee. `Some(ns)` is evidence of a target in another
    /// namespace: it stays `Unknown` and never resolves to a local function.
    pub fn learn_owned(
        &mut self,
        owner: &str,
        caller: &FunctionId,
        callee: &FunctionId,
        foreign_namespace: Option<&str>,
    ) -> bool {
        match self.nodes.get(caller) {
            Some(node) if node.live && node.owner == owner => {}
            _ => return false,
        }
        match foreign_namespace {
            None => self.add_learned(caller, callee.clone()),
            Some(value) => {
                let Ok(foreign) = Namespace::new(value) else {
                    return false;
                };
                let Some(node) = self.nodes.get_mut(caller) else {
                    return false;
                };
                if !node.foreign.insert((foreign, callee.clone())) {
                    return false;
                }
                self.refresh(&BTreeSet::from([caller.clone()]));
                true
            }
        }
    }

    /// Keep one conservative marker for all observed legacy targets of a caller.
    /// Like a learned edge, it expires when the caller re-registers.
    pub(crate) fn learn_opaque_owned(&mut self, owner: &str, caller: &FunctionId) {
        let Some(node) = self.nodes.get_mut(caller) else {
            return;
        };
        if node.live && node.owner == owner && !node.opaque_target {
            node.opaque_target = true;
            self.refresh(&BTreeSet::from([caller.clone()]));
        }
    }

    /// Marks `id` as hosted by the engine, or clears the mark. The caller proves
    /// the origin. A hosted function joins no sum, even when it is called.
    pub fn set_hosted(&mut self, id: &FunctionId, hosted: bool) {
        let changed = if hosted {
            self.hosted.insert(id.clone())
        } else {
            self.hosted.remove(id)
        };
        if changed {
            self.refresh(&BTreeSet::from([id.clone()]));
        }
    }

    /// Marks `id` as not routable when `owner` is its current owner. The facts
    /// stay in the graph, so callers keep the last contribution until the
    /// function registers again. A stale owner changes nothing: `Ok(false)`.
    pub fn disconnect(&mut self, id: &FunctionId, owner: &str) -> Result<bool, GraphError> {
        let node = self
            .nodes
            .get_mut(id)
            .ok_or_else(|| GraphError::UnknownFunction(id.clone()))?;
        if node.owner != owner || !node.live {
            return Ok(false);
        }
        node.live = false;
        self.refresh(&BTreeSet::from([id.clone()]));
        Ok(true)
    }

    /// Adds a local learned edge. `false` when it is already there.
    fn add_learned(&mut self, caller: &FunctionId, callee: FunctionId) -> bool {
        let old = self.deps_of(caller);
        let Some(node) = self.nodes.get_mut(caller) else {
            return false;
        };
        if !node.learned.insert(callee) {
            return false;
        }
        let new = node.dependencies();
        self.set_deps(caller, &old, &new);
        self.refresh(&BTreeSet::from([caller.clone()]));
        true
    }

    fn deps_of(&self, id: &FunctionId) -> BTreeSet<FunctionId> {
        self.nodes
            .get(id)
            .map(Node::dependencies)
            .unwrap_or_default()
    }

    /// Moves the reverse edges of `id` from `old` dependencies to `new` ones.
    fn set_deps(
        &mut self,
        id: &FunctionId,
        old: &BTreeSet<FunctionId>,
        new: &BTreeSet<FunctionId>,
    ) {
        for dep in old.difference(new) {
            if let Some(dependents) = self.reverse.get_mut(dep) {
                dependents.remove(id);
                if dependents.is_empty() {
                    self.reverse.remove(dep);
                }
            }
        }
        for dep in new.difference(old) {
            self.reverse
                .entry(dep.clone())
                .or_default()
                .insert(id.clone());
        }
    }

    /// Recomputes the views of `changed` and of every function that reaches
    /// them through the reverse edges, each visited once, then publishes.
    pub(super) fn refresh(&mut self, changed: &BTreeSet<FunctionId>) {
        let mut affected = BTreeSet::new();
        let mut pending: Vec<FunctionId> = changed.iter().cloned().collect();
        while let Some(id) = pending.pop() {
            if affected.insert(id.clone())
                && let Some(dependents) = self.reverse.get(&id)
            {
                pending.extend(dependents.iter().cloned());
            }
        }
        for id in affected {
            match self.view_of(&id) {
                Some(view) => {
                    self.views.insert(id, Arc::new(view));
                }
                None => {
                    self.views.remove(&id);
                }
            }
        }
        self.publish();
    }

    /// Publishes a snapshot. Its version hashes the namespace, the hosted marks
    /// and each function version, in order, with length-prefixed fields.
    pub(super) fn publish(&mut self) {
        let functions = self.views.clone();
        let mut enc = Enc::default();
        enc.str("namespace");
        enc.str(self.namespace.as_str());
        enc.len(self.hosted.len());
        for id in &self.hosted {
            enc.str(id.as_str());
        }
        enc.len(functions.len());
        for (id, view) in &functions {
            enc.str(id.as_str());
            enc.str(&view.version);
        }
        let version = format!("sha256:{}", hex::encode(Sha256::digest(enc.finish())));
        self.current = Arc::new(Snapshot {
            namespace: self.namespace.clone(),
            version,
            functions,
            hosted: self.hosted.clone(),
        });
    }
}

/// The graphs of all namespaces. A lookup always names its namespace.
#[derive(Debug, Default)]
pub struct NamespaceGraphs {
    graphs: BTreeMap<Namespace, NamespaceGraph>,
}

impl NamespaceGraphs {
    /// The graph of `namespace`, created empty when it is new.
    pub fn get_or_create(&mut self, namespace: &Namespace) -> &mut NamespaceGraph {
        self.graphs
            .entry(namespace.clone())
            .or_insert_with(|| NamespaceGraph::new(namespace.clone()))
    }

    /// The graph of `namespace`, if it exists. No fallback to another namespace.
    pub fn get(&self, namespace: &Namespace) -> Option<&NamespaceGraph> {
        self.graphs.get(namespace)
    }
}
