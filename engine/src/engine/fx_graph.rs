// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Mirror publication and removal, not registration requests. A worker commit
//! takes the owner lease before pinning the publication and writing the graph;
//! a hosted commit never needs an owner lease.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Weak},
};

use dashmap::DashMap;
use iii_fx_policy::{EarnedGrade, FunctionId};
use uuid::Uuid;

use super::{Engine, InvocationKind};
use crate::{
    function::{FunctionsRegistry, HandlerFn},
    fx::{
        FunctionEffects, WorkerFx,
        context::FxPath,
        graph::{GraphError, Namespace, NamespaceGraph, project_registration},
        refusal::denial_error,
    },
    observer::ObserverRegistry,
    protocol::ErrorBody,
    worker_connections::{WorkerConnection, WorkerConnectionRegistry},
};

// HTTP registration validates asynchronously and then publishes an in-process
// handler. The synchronous registry callback needs its actual origin even if
// the worker lost its lease in the meantime. Nothing here comes from metadata.
tokio::task_local! {
    pub(super) static PUBLICATION: WorkerPublication;
}

pub(super) struct WorkerPublication {
    pub namespace: String,
    pub function_id: String,
    pub owner: Uuid,
    pub kind: InvocationKind,
    pub effects: Option<Arc<FunctionEffects>>,
}

#[derive(Default)]
pub(crate) struct FxGraphs {
    // A graph update and its publication identities share one guard.
    namespaces: DashMap<String, PublishedGraph>,
}

struct PublishedGraph {
    graph: NamespaceGraph,
    publications: HashMap<String, Publication>,
}

struct Publication {
    handler: Weak<HandlerFn>,
    // `None` means the engine published the handler itself, regardless of name.
    worker: Option<(Uuid, InvocationKind)>,
}

impl Publication {
    fn matches(&self, handler: &Arc<HandlerFn>) -> bool {
        self.handler
            .upgrade()
            .is_some_and(|current| Arc::ptr_eq(&current, handler))
    }
}

impl PublishedGraph {
    fn new(namespace: Namespace) -> Self {
        Self {
            graph: NamespaceGraph::new(namespace),
            publications: HashMap::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.graph.is_empty() && self.publications.is_empty()
    }
}

pub(crate) enum RouteEvidence {
    Hosted,
    Worker {
        owner: Uuid,
        kind: InvocationKind,
        snapshot: Arc<crate::fx::graph::Snapshot>,
    },
}

type Owners = DashMap<(String, String), (Uuid, InvocationKind)>;

impl FxGraphs {
    pub(super) fn unpublish(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
    ) -> bool {
        // This callback can run under the owner CAS. Never read owners here.
        let mut changed = false;
        self.namespaces.remove_if_mut(namespace, |_, state| {
            if state
                .publications
                .get(function_id)
                .is_some_and(|p| p.matches(handler))
            {
                state.publications.remove(function_id);
                if let Ok(id) = FunctionId::new(function_id) {
                    // Removing a hosted mark can expose retained worker facts,
                    // including connections that relax an absence proof.
                    changed = state.graph.set_hosted(&id, false);
                }
            }
            state.is_empty()
        });
        changed
    }

    pub(super) fn publish(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        functions: &FunctionsRegistry,
        owners: &Owners,
        workers: &WorkerConnectionRegistry,
    ) -> bool {
        let Ok(ns) = Namespace::new(namespace) else {
            return false;
        };
        let commit = |worker: Option<&WorkerPublication>| {
            functions
                .commit_fx_publication(namespace, function_id, handler, || {
                    self.commit(
                        ns.clone(),
                        function_id,
                        handler,
                        worker.map(|p| (p, workers)),
                    )
                })
                .unwrap_or(false)
        };
        // Keep the claim pinned for a worker commit; a stale worker callback
        // must neither use the replacement's lease nor fall back to hosted.
        let worker_changed = PUBLICATION
            .try_with(|p| {
                if p.namespace != namespace || p.function_id != function_id {
                    return None;
                }
                Some(
                    owners
                        .get(&(namespace.to_owned(), function_id.to_owned()))
                        .is_some_and(|lease| *lease == (p.owner, p.kind) && commit(Some(p))),
                )
            })
            .ok()
            .flatten();
        worker_changed.unwrap_or_else(|| commit(None))
    }

    fn commit(
        &self,
        namespace: Namespace,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        worker: Option<(&WorkerPublication, &WorkerConnectionRegistry)>,
    ) -> bool {
        let id = FunctionId::new(function_id).ok();
        let mut state = self
            .namespaces
            .entry(namespace.as_str().to_owned())
            .or_insert_with(|| PublishedGraph::new(namespace));
        let changed = match (id, worker) {
            (Some(id), Some((worker, workers))) => {
                let effects = worker.effects.as_deref();
                let registration = project_registration(
                    id.clone(),
                    worker.owner.to_string(),
                    workers
                        .fx_ceiling(&worker.owner)
                        .map_or(EarnedGrade::Confirmed, Into::into),
                    effects.map_or(EarnedGrade::Unknown, |data| data.grade.into()),
                    effects.and_then(|data| data.list.as_deref()),
                );
                match state.graph.register_changed(registration) {
                    Ok((_, changed)) => state.graph.set_hosted(&id, false) || changed,
                    Err(err) => {
                        tracing::warn!(namespace = %state.graph.namespace().as_str(), %function_id, %err, "fx: published registration not represented");
                        return false;
                    }
                }
            }
            (Some(id), None) => state.graph.set_hosted(&id, true),
            (None, _) => false,
        };
        state.publications.insert(
            function_id.to_owned(),
            Publication {
                handler: Arc::downgrade(handler),
                worker: worker.map(|(p, _)| (p.owner, p.kind)),
            },
        );
        changed
    }

    /// The namespace teardown fixture seeds a synthetic hosted publication
    /// without registering a handler in the function registry.
    #[cfg(test)]
    pub(super) fn on_change(
        &self,
        change: crate::function::FunctionChange,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        _owners: &Owners,
        _workers: &WorkerConnectionRegistry,
    ) {
        use crate::function::FunctionChange;
        match change {
            FunctionChange::Registered => {
                self.commit(
                    Namespace::new(namespace).unwrap(),
                    function_id,
                    handler,
                    None,
                );
            }
            FunctionChange::Unregistered => {
                self.unpublish(namespace, function_id, handler);
            }
        }
    }

    /// Refuse to reuse the previous publication's facts if a new handler is
    /// already visible but its registration callback has not published yet.
    pub(crate) fn route_evidence(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
    ) -> Option<RouteEvidence> {
        let state = self.namespaces.get(namespace)?;
        let publication = state.publications.get(function_id)?;
        if !publication.matches(handler) {
            return None;
        }
        Some(match publication.worker {
            None => RouteEvidence::Hosted,
            Some((owner, kind)) => RouteEvidence::Worker {
                owner,
                kind,
                snapshot: state.graph.snapshot(),
            },
        })
    }

    pub(super) fn disconnect(&self, namespace: &str, function_id: &str, owner: &Uuid) {
        let Ok(id) = FunctionId::new(function_id) else {
            return;
        };
        // Disconnect keeps the facts of reachable dependencies. Collected
        // nodes supplied no facts to live callers, so it cannot grant access.
        self.namespaces.remove_if_mut(namespace, |_, graph| {
            match graph.graph.disconnect(&id, &owner.to_string()) {
                // A claim may be released before its first publication (HTTP validation).
                Ok(_) | Err(GraphError::UnknownFunction(_)) => (),
                Err(err) => {
                    tracing::warn!(%namespace, %function_id, %err, "fx: could not mark disconnect")
                }
            }
            graph.is_empty()
        });
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self, namespace: &str) -> Option<Arc<crate::fx::graph::Snapshot>> {
        self.namespaces
            .get(namespace)
            .map(|graph| graph.graph.snapshot())
    }
}

impl FxGraphs {
    /// Check the exact resolved handler against one snapshot. A missing or
    /// replaced publication is not evidence of a permitted effect chain.
    pub(crate) fn check_route(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        path: &FxPath,
    ) -> Result<FxPath, ErrorBody> {
        Self::check_evidence(
            namespace,
            function_id,
            self.route_evidence(namespace, function_id, handler),
            path,
        )
    }

    /// Preview uses the transport of the same publication whose effects were checked.
    pub(super) fn check_route_with_transport(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        path: &FxPath,
    ) -> Result<(FxPath, Option<(Uuid, InvocationKind)>), ErrorBody> {
        let evidence = self.route_evidence(namespace, function_id, handler);
        let transport = match &evidence {
            Some(RouteEvidence::Worker { owner, kind, .. }) => Some((*owner, *kind)),
            _ => None,
        };
        Self::check_evidence(namespace, function_id, evidence, path).map(|path| (path, transport))
    }

    pub(crate) fn check_evidence(
        namespace: &str,
        function_id: &str,
        evidence: Option<RouteEvidence>,
        path: &FxPath,
    ) -> Result<FxPath, ErrorBody> {
        let unavailable = || {
            ErrorBody::new(
                "FX_DENIED",
                format!("No current FX policy evidence for {function_id} in namespace {namespace}"),
            )
        };
        let evidence = evidence.ok_or_else(unavailable)?;
        let RouteEvidence::Worker {
            owner, snapshot, ..
        } = evidence
        else {
            // The hosted query inspects the path *before* this target. Worker
            // publications never get this exception, regardless of their id.
            return Ok(if super::fx_check::is_fx_check(namespace, function_id) {
                path.clone()
            } else {
                path.entered(function_id, false)
            });
        };
        let entered = path.entered(function_id, true);
        let id = FunctionId::new(function_id).map_err(|_| unavailable())?;
        let view = snapshot
            .function(&id)
            .filter(|view| view.live && view.owner == owner.to_string())
            .ok_or_else(unavailable)?;
        let entry = path.is_entry();
        let (outcome, grade) = if entry {
            (
                view.evaluate_entry(path.as_ref()),
                view.entry.effective_grade(),
            )
        } else {
            (
                iii_fx_policy::evaluate(path.as_ref(), &view.hop),
                view.hop.effective_grade(),
            )
        };
        outcome
            .map_err(|denial| denial_error(&denial, grade, entered.calls(), snapshot.version()))?;
        Ok(entered)
    }
}

type PendingRefreshes = Vec<(Arc<ObserverRegistry>, String)>;

tokio::task_local! {
    static DEFERRED_REFRESH: RefCell<PendingRefreshes>;
}

/// Synchronous registry listeners can run inside the engine's publication
/// gates or an owner CAS. Batch their graph refreshes until the outermost
/// mutation has released those guards, without delaying listener callbacks.
pub(super) fn defer_refresh<T>(mutate: impl FnOnce() -> T) -> T {
    if DEFERRED_REFRESH.try_with(|_| ()).is_ok() {
        return mutate();
    }
    let (result, namespaces) = DEFERRED_REFRESH.sync_scope(RefCell::default(), || {
        let result = mutate();
        (result, DEFERRED_REFRESH.with(RefCell::take))
    });
    for (observers, namespace) in namespaces {
        observers.refresh_pending_fx_in_namespace(&namespace);
    }
    result
}

pub(super) fn refresh_namespace(
    observers: &Arc<ObserverRegistry>,
    workers: &WorkerConnectionRegistry,
    namespace: &str,
) {
    if !workers.has_fx_scope() {
        return;
    }
    if DEFERRED_REFRESH
        .try_with(|pending| {
            let mut pending = pending.borrow_mut();
            if !pending
                .iter()
                .any(|(registry, ns)| Arc::ptr_eq(observers, registry) && ns == namespace)
            {
                pending.push((observers.clone(), namespace.to_owned()));
            }
        })
        .is_err()
    {
        observers.refresh_pending_fx_in_namespace(namespace);
    }
}

impl Engine {
    pub(crate) fn set_worker_fx(
        &self,
        worker_id: &Uuid,
        fx: WorkerFx,
        scope: Option<iii_fx_policy::ScopeLimit>,
    ) {
        let installed = self.worker_registry.set_worker_fx(worker_id, fx, scope);
        let namespace = self
            .already_fixed_namespace(worker_id)
            .unwrap_or_else(|| crate::protocol::DEFAULT_NAMESPACE.to_owned());
        let changed = {
            if let Some(mut graph) = self.fx_graphs.namespaces.get_mut(&namespace)
                && let Some(current) = self.worker_registry.fx_ceiling(worker_id)
            {
                // Read the current ceiling inside the shard used by register:
                // neither a publication nor a second setter can revert it.
                graph
                    .graph
                    .set_owner_ceiling(&worker_id.to_string(), current.into())
            } else {
                false
            }
        };
        if changed {
            refresh_namespace(&self.observers, &self.worker_registry, &namespace);
        }
        if let Some(installed) = installed {
            self.observers.refresh_pending_fx(*worker_id);
            installed.installed.notify_waiters();
        }
    }

    pub(super) fn learn_fx_call(
        &self,
        worker: &WorkerConnection,
        caller_id: &str,
        target_ns: &str,
        callee_id: &str,
    ) {
        // The engine strips a session's registration prefix before delivering
        // a call to its handler. The SDK reports that handler-local id back.
        let caller_id = super::resolve_registration_id(worker, caller_id);
        let Ok(caller) = FunctionId::new(&caller_id) else {
            return;
        };
        let callee = FunctionId::new(callee_id).ok();
        // A live worker publication, not a guessed name, a retained contribution,
        // or a hosted function. Read source state without building policy views.
        if !self
            .functions
            .with_function(target_ns, callee_id, |function| function.is_some())
        {
            return;
        }
        let caller_ns = self.connection_namespace(worker);
        let published_worker = match &callee {
            // Local availability is checked under the caller's write guard.
            Some(_) if target_ns == caller_ns => true,
            Some(id) => self
                .fx_graphs
                .namespaces
                .get(target_ns)
                .is_some_and(|graph| graph.graph.is_live_worker(id)),
            None => self
                .function_owners
                .contains_key(&(target_ns.to_owned(), callee_id.to_owned())),
        };
        if !published_worker {
            return;
        }
        let key = (caller_ns.clone(), caller_id);
        let changed_local = {
            let Some(lease) = self
                .function_owners
                .get(&key)
                .filter(|lease| lease.0 == worker.id)
            else {
                return;
            };
            let Some(mut graph) = self.fx_graphs.namespaces.get_mut(&caller_ns) else {
                return;
            };
            let Some(callee) = callee else {
                // Opaque and foreign markers only lower the chain grade.
                graph
                    .graph
                    .learn_opaque_owned(&lease.0.to_string(), &caller);
                return;
            };
            let foreign = (target_ns != caller_ns).then_some(target_ns);
            // A repeated local hop only needs the caller's source record.
            if foreign.is_none() && graph.graph.has_learned(&caller, &callee) {
                return;
            }
            graph
                .graph
                .learn_owned(&lease.0.to_string(), &caller, &callee, foreign)
                && foreign.is_none()
        };
        // A new local dependency can add a covered connection, replacing the
        // (possibly higher-grade) proof required for absence of connections.
        if changed_local {
            refresh_namespace(&self.observers, &self.worker_registry, &caller_ns);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::function::{Function, FunctionResult};
    use serde_json::{Value, json};

    #[tokio::test]
    async fn late_hosted_callback_does_not_replace_newer_fx_evidence() {
        const ID: &str = "host::route";
        const NS: &str = "test";
        let engine = Engine::new();
        let hosted = |value: &'static str| Function {
            handler: Arc::new(move |_, _, _, _| {
                Box::pin(async move { FunctionResult::Success(Some(json!(value))) })
            }),
            encoded_handler: None,
            _function_id: ID.into(),
            _description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            effects: None,
        };
        let old = hosted("old");
        let new = hosted("new");
        let newest_handler = new.handler.clone();
        let original = engine.functions.observer_listener_for_test();
        let functions = Arc::downgrade(&engine.functions);
        let old_handler = old.handler.clone();
        engine
            .functions
            .set_observer_listener(Arc::new(move |change, ns, id, handler| {
                if Arc::ptr_eq(handler, &old_handler) {
                    // Finish the newer publication from inside the older callback,
                    // before forwarding the older one to the real FX listener.
                    functions
                        .upgrade()
                        .unwrap()
                        .register_function_ns(ns, id.into(), new.clone());
                }
                original(change, ns, id, handler);
            }));
        engine.functions.register_function_ns(NS, ID.into(), old);

        let function = engine.functions.get(NS, ID).unwrap();
        assert!(Arc::ptr_eq(&function.handler, &newest_handler));
        let scope = serde_json::from_value(json!({
            "origin": {"worker": "viewer"},
            "tiers": [{"name": "reader", "grade": "declared", "effects": {"read": "all", "connects": "all"}}]
        }))
        .unwrap();
        engine
            .fx_graphs
            .check_route(NS, ID, &function.handler, &FxPath::root(&scope))
            .unwrap();
        assert!(matches!(
            function.call_handler(None, Value::Null, None).await,
            FunctionResult::Success(Some(value)) if value == json!("new")
        ));
    }
}
