// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Mirror publication and removal, not registration requests. The owner lease
//! always precedes the graph lock; no graph operation acquires an owner lease.

use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use dashmap::DashMap;
use iii_fx_policy::FunctionId;
use uuid::Uuid;

use super::{Engine, InvocationKind};
use crate::{
    function::{FunctionChange, FunctionsRegistry, HandlerFn},
    fx::{
        FunctionEffects, WorkerFx,
        context::FxPath,
        graph::{GraphError, Namespace, NamespaceGraph, Registration},
        refusal::denial_error,
    },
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
    worker: Option<Uuid>,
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
        snapshot: Arc<crate::fx::graph::Snapshot>,
    },
}

type Owners = DashMap<(String, String), (Uuid, InvocationKind)>;

impl FxGraphs {
    pub(super) fn on_change(
        &self,
        change: FunctionChange,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        owners: &Owners,
        workers: &WorkerConnectionRegistry,
    ) {
        if change == FunctionChange::Unregistered {
            // Called under the owner CAS on worker teardown: do not read owners.
            self.namespaces.remove_if_mut(namespace, |_, state| {
                if state
                    .publications
                    .get(function_id)
                    .is_some_and(|p| p.matches(handler))
                {
                    state.publications.remove(function_id);
                    if let Ok(id) = FunctionId::new(function_id) {
                        state.graph.set_hosted(&id, false);
                    }
                }
                state.is_empty()
            });
            return;
        }
        self.publish(namespace, function_id, handler, owners, workers);
        FunctionsRegistry::finish_fx_publication(handler);
    }

    fn publish(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        owners: &Owners,
        workers: &WorkerConnectionRegistry,
    ) {
        let Ok(ns) = Namespace::new(namespace) else {
            return;
        };
        let worker_publication = PUBLICATION.try_with(|p| {
            if p.namespace != namespace || p.function_id != function_id {
                return false;
            }
            // The HTTP validator may have outlived its claim. Never publish
            // old evidence on the replacement's behalf or mark it as hosted.
            if let Some(lease) = owners.get(&(namespace.to_owned(), function_id.to_owned()))
                && *lease == (p.owner, p.kind)
            {
                let mut state = self.namespaces.entry(namespace.to_owned())
                    .or_insert_with(|| PublishedGraph::new(ns.clone()));
                if let Ok(id) = FunctionId::new(function_id) {
                    state.graph.set_hosted(&id, false);
                    let registration = Registration::from_worker(id, p.owner.to_string(),
                        workers.fx_ceiling(&p.owner), p.effects.as_deref());
                    if let Err(err) = state.graph.register(registration) {
                        tracing::warn!(%namespace, %function_id, %err, "fx: published registration not represented");
                        return true;
                    }
                }
                state.publications.insert(function_id.to_owned(), Publication { handler: Arc::downgrade(handler), worker: Some(p.owner) });
            }
            true
        }).unwrap_or(false);
        if !worker_publication {
            let mut state = self
                .namespaces
                .entry(namespace.to_owned())
                .or_insert_with(|| PublishedGraph::new(ns));
            if let Ok(id) = FunctionId::new(function_id) {
                state.graph.set_hosted(&id, true);
            }
            state.publications.insert(
                function_id.to_owned(),
                Publication {
                    handler: Arc::downgrade(handler),
                    worker: None,
                },
            );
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
            Some(owner) => RouteEvidence::Worker {
                owner,
                snapshot: state.graph.snapshot(),
            },
        })
    }

    pub(super) fn disconnect(&self, namespace: &str, function_id: &str, owner: &Uuid) {
        let Ok(id) = FunctionId::new(function_id) else {
            return;
        };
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
        let RouteEvidence::Worker { owner, snapshot } = evidence else {
            return Ok(path.entered(function_id, false));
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
        if let Some(mut graph) = self.fx_graphs.namespaces.get_mut(&namespace)
            && let Some(current) = self.worker_registry.fx_ceiling(worker_id)
        {
            // Read the current ceiling *inside* the same shard used by register:
            // neither a first publication nor a second setter can revert it.
            graph
                .graph
                .set_owner_ceiling(&worker_id.to_string(), current.into());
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
        if let Some(lease) = self.function_owners.get(&key)
            && lease.0 == worker.id
            && let Some(mut graph) = self.fx_graphs.namespaces.get_mut(&caller_ns)
        {
            let Some(callee) = callee else {
                graph
                    .graph
                    .learn_opaque_owned(&worker.id.to_string(), &caller);
                return;
            };
            let foreign = (target_ns != caller_ns).then_some(target_ns);
            // A repeated local hop only needs the caller's source record.
            if foreign.is_none() && graph.graph.has_learned(&caller, &callee) {
                return;
            }
            graph
                .graph
                .learn_owned(&worker.id.to_string(), &caller, &callee, foreign);
        }
    }
}
