// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The mutable side of a namespace graph: registrations, learned calls, ceilings,
//! hosted marks, the engine's hosted ids and disconnects. Writes mark changed roots;
//! readers rebuild only affected views.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};

use crate::{EarnedGrade, Evidence, FunctionId};
use sha2::{Digest, Sha256};

use super::view::Enc;
use super::{
    FunctionView, GraphError, Namespace, Outcome, OwnItems, Registration, Snapshot, Source,
};

/// What the graph keeps of one registered function.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Node {
    pub(super) owner: String,
    pub(super) live: bool,
    pub(super) grade: EarnedGrade,
    pub(super) ceiling: EarnedGrade,
    /// The seal of the owner and the proof of this function. Count only while `live`.
    pub(super) evidence: Evidence,
    pub(super) items: OwnItems,
    /// Local calls the engine learned from this function. Owned by this caller only.
    pub(super) learned: BTreeSet<FunctionId>,
    /// Calls to other namespaces, as evidence of an unknown target.
    pub(super) foreign: BTreeSet<(Namespace, FunctionId)>,
    /// A routed worker target had no representable policy id. No raw legacy ids are retained.
    pub(super) opaque_target: bool,
}

impl Node {
    /// The grade this node gives a chain now (`run_grade`).
    pub(super) fn run_grade(&self) -> EarnedGrade {
        crate::run_grade(self.grade, self.ceiling, self.live_evidence())
    }

    /// The evidence that counts now.
    pub(super) fn live_evidence(&self) -> Evidence {
        super::live(self.live, self.evidence)
    }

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

#[derive(Debug, Default)]
struct ViewCache {
    views: BTreeMap<FunctionId, Arc<FunctionView>>,
    dirty: BTreeSet<FunctionId>,
}

/// The call graph of one namespace. It never reads another namespace: the
/// engine's hosted ids are given to it.
#[derive(Debug)]
pub struct NamespaceGraph {
    pub(super) namespace: Namespace,
    pub(super) nodes: BTreeMap<FunctionId, Node>,
    /// Functions of this namespace whose origin is proven to be the engine.
    pub(super) hosted: BTreeSet<FunctionId>,
    /// The ids the engine hosts in its own namespace, which workers of this one
    /// call there. Each counts only for an id that this namespace holds no
    /// registration of (`hosts`).
    pub(super) engine_hosted: Arc<BTreeSet<FunctionId>>,
    reverse: BTreeMap<FunctionId, BTreeSet<FunctionId>>,
    cache: Mutex<ViewCache>,
    current: OnceLock<Arc<Snapshot>>,
    #[cfg(test)]
    pub(super) orphan_sweeps: usize,
}

impl NamespaceGraph {
    /// An empty graph of `namespace`.
    pub fn new(namespace: Namespace) -> Self {
        Self {
            namespace,
            nodes: BTreeMap::new(),
            hosted: BTreeSet::new(),
            engine_hosted: Arc::default(),
            reverse: BTreeMap::new(),
            cache: Mutex::default(),
            current: OnceLock::new(),
            #[cfg(test)]
            orphan_sweeps: 0,
        }
    }

    /// The namespace of the graph.
    pub fn namespace(&self) -> &Namespace {
        &self.namespace
    }

    /// The first reader after a change derives affected views under the namespace read guard.
    /// Unaffected views are shared with earlier snapshots; an acquired snapshot never changes.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(self.current.get_or_init(|| self.build_snapshot()))
    }

    /// Whether the graph holds neither worker nor hosted function evidence of
    /// its own. The engine's hosted ids are not evidence of this namespace.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.hosted.is_empty()
    }

    /// The ids that this namespace marks as hosted by the engine.
    pub fn hosted_ids(&self) -> &BTreeSet<FunctionId> {
        &self.hosted
    }

    /// Whether a call to `id` reaches a function that the engine hosts: a local
    /// hosted mark, or an id of the engine's set when this namespace holds no
    /// registration of it, live or retained. A local worker function always wins.
    pub(super) fn hosts(&self, id: &FunctionId) -> bool {
        self.hosted.contains(id) || self.engine_hosts(id)
    }

    /// Whether `id` is hosted only by the engine's set.
    fn engine_hosts(&self, id: &FunctionId) -> bool {
        !self.hosted.contains(id) && !self.nodes.contains_key(id) && self.engine_hosted.contains(id)
    }

    /// Whether an id is a live worker registration rather than a hosted function.
    pub fn is_live_worker(&self, id: &FunctionId) -> bool {
        !self.hosted.contains(id) && self.nodes.get(id).is_some_and(|node| node.live)
    }

    /// Whether the caller already holds this learned local edge.
    pub fn has_learned(&self, caller: &FunctionId, callee: &FunctionId) -> bool {
        self.nodes
            .get(caller)
            .is_some_and(|node| node.learned.contains(callee))
    }

    #[cfg(test)]
    pub(super) fn snapshot_is_cached(&self) -> bool {
        self.current.get().is_some()
    }

    /// Registers a function, replacing the entry of the same id. The learned and
    /// foreign calls of the replaced function are dropped; the calls of other
    /// callers stay. An engine-hosted registration is ignored by its source mark.
    pub fn register(&mut self, registration: Registration) -> Result<Outcome, GraphError> {
        self.register_changed(registration)
            .map(|(outcome, _)| outcome)
    }

    /// Also reports whether the graph facts changed, independently of whether
    /// the engine published a new handler for the function.
    pub fn register_changed(
        &mut self,
        registration: Registration,
    ) -> Result<(Outcome, bool), GraphError> {
        if registration.source == Source::EngineHosted {
            return Ok((Outcome::Ignored, false));
        }
        if registration.owner.is_empty() {
            return Err(GraphError::InvalidName {
                kind: "owner",
                value: registration.owner,
            });
        }
        let id = registration.function_id;
        let node = Node {
            owner: registration.owner,
            live: true,
            grade: registration.grade,
            ceiling: registration.ceiling,
            evidence: registration.evidence,
            items: registration.items,
            learned: BTreeSet::new(),
            foreign: BTreeSet::new(),
            opaque_target: false,
        };
        if self.nodes.get(&id) == Some(&node) {
            return Ok((Outcome::Replaced, false));
        }
        let new_deps = node.dependencies();
        let (outcome, old_deps) = match self.nodes.insert(id.clone(), node) {
            Some(old) => (Outcome::Replaced, old.dependencies()),
            None => (Outcome::Registered, BTreeSet::new()),
        };
        for dep in old_deps.difference(&new_deps) {
            self.unlink(dep, &id);
        }
        for dep in new_deps.difference(&old_deps) {
            self.reverse
                .entry(dep.clone())
                .or_default()
                .insert(id.clone());
        }
        if old_deps
            .difference(&new_deps)
            .any(|dep| self.nodes.get(dep).is_some_and(|n| !n.live))
        {
            self.collect_orphans();
        }
        self.invalidate(&id);
        Ok((outcome, true))
    }

    /// Changes the ceiling of a function without registering it again.
    pub fn set_ceiling(&mut self, id: &FunctionId, ceiling: EarnedGrade) -> Result<(), GraphError> {
        let node = self
            .nodes
            .get_mut(id)
            .ok_or_else(|| GraphError::UnknownFunction(id.clone()))?;
        if node.ceiling != ceiling {
            node.ceiling = ceiling;
            self.invalidate(id);
        }
        Ok(())
    }

    /// Changes the ceiling of every live registration of `owner`, and publishes
    /// once. Registrations of other owners and disconnected ones keep theirs.
    /// Returns whether any ceiling changed.
    pub fn set_owner_ceiling(&mut self, owner: &str, ceiling: EarnedGrade) -> bool {
        let mut changed = Vec::new();
        for (id, node) in &mut self.nodes {
            if node.live && node.owner == owner && node.ceiling != ceiling {
                node.ceiling = ceiling;
                changed.push(id.clone());
            }
        }
        for id in &changed {
            self.invalidate(id);
        }
        !changed.is_empty()
    }

    /// Sets the ceiling of every disconnected registration of `owner`, and publishes
    /// once. Callers keep reading a retained node: a breach recorded after its owner
    /// left must reach them, and so must its clear. Returns whether any ceiling changed.
    pub fn set_retained_ceiling(&mut self, owner: &str, ceiling: EarnedGrade) -> bool {
        let mut changed = Vec::new();
        for (id, node) in &mut self.nodes {
            if !node.live && node.owner == owner && node.ceiling != ceiling {
                node.ceiling = ceiling;
                changed.push(id.clone());
            }
        }
        for id in &changed {
            self.invalidate(id);
        }
        !changed.is_empty()
    }

    /// Whether any registration of `owner`, live or retained, is in the graph.
    pub fn has_owner(&self, owner: &str) -> bool {
        self.nodes.values().any(|node| node.owner == owner)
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
            None => self.is_live_worker(callee) && self.add_learned(caller, callee.clone()),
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
                self.invalidate(caller);
                true
            }
        }
    }

    /// Keep one conservative marker for all observed legacy targets of a caller.
    /// Like a learned edge, it expires when the caller re-registers.
    pub fn learn_opaque_owned(&mut self, owner: &str, caller: &FunctionId) {
        let Some(node) = self.nodes.get_mut(caller) else {
            return;
        };
        if node.live && node.owner == owner && !node.opaque_target {
            node.opaque_target = true;
            self.invalidate(caller);
        }
    }

    /// Marks `id` as hosted by the engine, or clears the mark. The caller proves
    /// the origin. A hosted function joins no sum, even when it is called.
    /// Returns whether the mark changed.
    pub fn set_hosted(&mut self, id: &FunctionId, hosted: bool) -> bool {
        let changed = if hosted {
            self.hosted.insert(id.clone())
        } else {
            self.hosted.remove(id)
        };
        if changed {
            self.invalidate(id);
        }
        changed
    }

    /// Sets the ids that the engine hosts in its own namespace. A call to one
    /// joins no sum, as a call to a local hosted function does, while this
    /// namespace holds no registration and no hosted mark of that id. The ids
    /// that this namespace calls are part of the snapshot version. Returns
    /// whether a call of this namespace changed: a change of an id that no
    /// function here calls or copies keeps the snapshot.
    pub fn set_engine_hosted(&mut self, ids: Arc<BTreeSet<FunctionId>>) -> bool {
        if self.engine_hosted == ids {
            return false;
        }
        let called: Vec<_> = self
            .engine_hosted
            .symmetric_difference(&ids)
            .filter(|id| {
                self.reverse.contains_key(*id)
                    && !self.hosted.contains(*id)
                    && !self.nodes.contains_key(*id)
            })
            .cloned()
            .collect();
        self.engine_hosted = ids;
        for id in &called {
            self.invalidate(id);
        }
        !called.is_empty()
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
        // No caller can observe this node, and no other node can be retained by it.
        if !self.reverse.contains_key(id)
            && node.items.calls.is_empty()
            && node.learned.is_empty()
            && node.items.copies.is_empty()
        {
            self.nodes.remove(id);
            self.forget_view(id);
        } else {
            self.collect_orphans();
        }
        self.invalidate(id);
        Ok(true)
    }

    /// Sets whether every live registration of `owner` has a live seal, and
    /// publishes once. A disconnected registration keeps its mark, which counts
    /// for nothing while it is not live. Returns whether any mark changed.
    pub fn set_owner_seal(&mut self, owner: &str, sealed: bool) -> bool {
        let mut changed = Vec::new();
        for (id, node) in &mut self.nodes {
            if node.live && node.owner == owner && node.evidence.sealed != sealed {
                node.evidence.sealed = sealed;
                changed.push(id.clone());
            }
        }
        for id in &changed {
            self.invalidate(id);
        }
        !changed.is_empty()
    }

    /// Sets whether each live registration of `owner` has a proof, and publishes once.
    /// `proved` gets the effects that the function registered: a proof counts only for a
    /// registration whose effects cover its bound. Returns whether any mark changed.
    pub fn set_owner_proofs(
        &mut self,
        owner: &str,
        mut proved: impl FnMut(&FunctionId, &OwnItems) -> bool,
    ) -> bool {
        let mut changed = Vec::new();
        for (id, node) in &mut self.nodes {
            if !node.live || node.owner != owner {
                continue;
            }
            let mark = proved(id, &node.items);
            if node.evidence.proved != mark {
                node.evidence.proved = mark;
                changed.push(id.clone());
            }
        }
        for id in &changed {
            self.invalidate(id);
        }
        !changed.is_empty()
    }

    /// Sets the seal mark of every live registration from `sealed`, asked once
    /// per owner, and publishes once. Returns whether any mark changed.
    pub fn set_seals(&mut self, mut sealed: impl FnMut(&str) -> bool) -> bool {
        let mut marks: BTreeMap<String, bool> = BTreeMap::new();
        let mut changed = Vec::new();
        for (id, node) in &mut self.nodes {
            if !node.live {
                continue;
            }
            let mark = match marks.get(&node.owner) {
                Some(mark) => *mark,
                None => {
                    let mark = sealed(&node.owner);
                    marks.insert(node.owner.clone(), mark);
                    mark
                }
            };
            if node.evidence.sealed != mark {
                node.evidence.sealed = mark;
                changed.push(id.clone());
            }
        }
        for id in &changed {
            self.invalidate(id);
        }
        !changed.is_empty()
    }

    /// Adds a local learned edge. `false` when it is already there.
    fn add_learned(&mut self, caller: &FunctionId, callee: FunctionId) -> bool {
        let Some(node) = self.nodes.get_mut(caller) else {
            return false;
        };
        if !node.learned.insert(callee.clone()) {
            return false;
        }
        self.reverse
            .entry(callee)
            .or_default()
            .insert(caller.clone());
        self.invalidate(caller);
        true
    }

    fn invalidate(&mut self, id: &FunctionId) {
        self.current.take();
        let cache = self.cache.get_mut().unwrap_or_else(|p| p.into_inner());
        if self.nodes.contains_key(id)
            || self.reverse.contains_key(id)
            || cache.views.contains_key(id)
        {
            cache.dirty.insert(id.clone());
        }
    }

    fn unlink(&mut self, dependency: &FunctionId, caller: &FunctionId) {
        if let Some(callers) = self.reverse.get_mut(dependency) {
            callers.remove(caller);
            if callers.is_empty() {
                self.reverse.remove(dependency);
            }
        }
    }

    /// A disconnected cycle is not its own root. Follow the same declared,
    /// learned and copy dependencies that can supply evidence to a live node.
    fn collect_orphans(&mut self) {
        #[cfg(test)]
        {
            self.orphan_sweeps += 1;
        }
        let mut pending: Vec<_> = self
            .nodes
            .iter()
            .filter(|(_, node)| node.live)
            .map(|(id, _)| id.clone())
            .collect();
        let mut keep = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if keep.insert(id.clone())
                && let Some(node) = self.nodes.get(&id)
            {
                pending.extend(node.dependencies());
            }
        }
        // Not `extract_if`: stable since 1.91, above this crate's MSRV.
        let doomed: Vec<_> = self
            .nodes
            .keys()
            .filter(|id| !keep.contains(*id))
            .cloned()
            .collect();
        let discarded: Vec<_> = doomed
            .into_iter()
            .filter_map(|id| self.nodes.remove(&id).map(|node| (id, node)))
            .collect();
        for (id, node) in discarded {
            for dep in node.dependencies() {
                self.unlink(&dep, &id);
            }
            self.forget_view(&id);
        }
    }

    fn forget_view(&mut self, id: &FunctionId) {
        let cache = self.cache.get_mut().unwrap_or_else(|p| p.into_inner());
        cache.views.remove(id);
        cache.dirty.remove(id);
    }

    fn build_snapshot(&self) -> Arc<Snapshot> {
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        let mut pending: Vec<_> = std::mem::take(&mut cache.dirty).into_iter().collect();
        let mut affected = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if affected.insert(id.clone())
                && let Some(callers) = self.reverse.get(&id)
            {
                pending.extend(callers.iter().cloned());
            }
        }
        for id in affected {
            match self.view_of(&id) {
                Some(view) => {
                    cache.views.insert(id, Arc::new(view));
                }
                None => {
                    cache.views.remove(&id);
                }
            }
        }
        let functions = cache.views.clone();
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
        // The engine's ids that this namespace calls, as an optional trailing
        // field: the counts above end the earlier fields, and a graph that calls
        // none keeps its version.
        let called: Vec<_> = self
            .reverse
            .keys()
            .filter(|id| self.engine_hosts(id))
            .collect();
        if !called.is_empty() {
            enc.str("engine-hosted");
            enc.len(called.len());
            for id in called {
                enc.str(id.as_str());
            }
        }
        let version = format!("sha256:{}", hex::encode(Sha256::digest(enc.finish())));
        Arc::new(Snapshot {
            namespace: self.namespace.clone(),
            version,
            functions,
            hosted: self.hosted.clone(),
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_graph_updates_keep_the_existing_snapshot() {
        let mut graph = NamespaceGraph::new(Namespace::new("test").unwrap());
        let id = FunctionId::new("worker::route").unwrap();
        let registration = Registration {
            function_id: id.clone(),
            source: Source::Worker,
            owner: "worker".into(),
            grade: EarnedGrade::Declared,
            ceiling: EarnedGrade::Declared,
            evidence: Evidence::NONE,
            items: OwnItems::default(),
        };
        assert_eq!(
            graph.register_changed(registration.clone()),
            Ok((Outcome::Registered, true))
        );
        let snapshot = graph.snapshot();

        assert_eq!(
            graph.register_changed(registration),
            Ok((Outcome::Replaced, false))
        );
        assert!(!graph.set_owner_ceiling("worker", EarnedGrade::Declared));
        assert!(!graph.set_owner_seal("worker", false));
        assert!(!graph.set_hosted(&id, false));
        assert!(Arc::ptr_eq(&snapshot, &graph.snapshot()));
    }
}
