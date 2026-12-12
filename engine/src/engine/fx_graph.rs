// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Mirror publication and removal, not registration requests. The owner lease
//! always precedes the graph lock; no graph operation acquires an owner lease.

use std::sync::Arc;

use dashmap::DashMap;
use iii_fx_policy::FunctionId;
use uuid::Uuid;

use super::{Engine, InvocationKind};
use crate::{
    function::FunctionChange,
    fx::{
        FunctionEffects, WorkerFx,
        graph::{GraphError, Namespace, NamespaceGraph, Registration},
    },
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
pub(super) struct FxGraphs {
    // Sharded writes; a call never takes two graph guards at once.
    namespaces: DashMap<String, NamespaceGraph>,
}

type Owners = DashMap<(String, String), (Uuid, InvocationKind)>;

impl FxGraphs {
    pub(super) fn on_change(
        &self,
        change: FunctionChange,
        namespace: &str,
        function_id: &str,
        owners: &Owners,
        workers: &WorkerConnectionRegistry,
    ) {
        let Ok(id) = FunctionId::new(function_id) else {
            // Routing also accepts legacy ids outside the policy name grammar.
            tracing::debug!(%namespace, %function_id, "fx: function id cannot be represented in the graph");
            return;
        };
        if change == FunctionChange::Unregistered {
            // Called under the owner CAS on worker teardown: do not read owners.
            self.namespaces.remove_if_mut(namespace, |_, graph| {
                graph.set_hosted(&id, false);
                graph.is_empty()
            });
            return;
        }
        let Ok(ns) = Namespace::new(namespace) else {
            tracing::warn!(%namespace, %function_id, "fx: namespace cannot be represented in the graph");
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
                let mut graph = self.namespaces.entry(namespace.to_owned())
                    .or_insert_with(|| NamespaceGraph::new(ns.clone()));
                graph.set_hosted(&id, false);
                let registration = Registration::from_worker(id.clone(), p.owner.to_string(),
                    workers.fx_ceiling(&p.owner), p.effects.as_deref());
                if let Err(err) = graph.register(registration) {
                    tracing::warn!(%namespace, %function_id, %err, "fx: published registration not represented");
                }
            }
            true
        }).unwrap_or(false);
        if !worker_publication {
            self.namespaces
                .entry(namespace.to_owned())
                .or_insert_with(|| NamespaceGraph::new(ns))
                .set_hosted(&id, true);
        }
    }

    pub(super) fn disconnect(&self, namespace: &str, function_id: &str, owner: &Uuid) {
        let Ok(id) = FunctionId::new(function_id) else {
            return;
        };
        self.namespaces.remove_if_mut(namespace, |_, graph| {
            match graph.disconnect(&id, &owner.to_string()) {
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
        self.namespaces.get(namespace).map(|graph| graph.snapshot())
    }
}

impl Engine {
    pub(crate) fn set_worker_fx(&self, worker_id: &Uuid, fx: WorkerFx) {
        self.worker_registry.set_worker_fx(worker_id, fx);
        let namespace = self
            .already_fixed_namespace(worker_id)
            .unwrap_or_else(|| crate::protocol::DEFAULT_NAMESPACE.to_owned());
        if let Some(mut graph) = self.fx_graphs.namespaces.get_mut(&namespace)
            && let Some(current) = self.worker_registry.fx_ceiling(worker_id)
        {
            // Read the current ceiling *inside* the same shard used by register:
            // neither a first publication nor a second setter can revert it.
            graph.set_owner_ceiling(&worker_id.to_string(), current.into());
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
                .is_some_and(|graph| graph.is_live_worker(id)),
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
                graph.learn_opaque_owned(&worker.id.to_string(), &caller);
                return;
            };
            let foreign = (target_ns != caller_ns).then_some(target_ns);
            // A repeated local hop only needs the caller's source record.
            if foreign.is_none() && graph.has_learned(&caller, &callee) {
                return;
            }
            graph.learn_owned(&worker.id.to_string(), &caller, &callee, foreign);
        }
    }
}
