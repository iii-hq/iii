// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Mirror publication and removal, not registration requests. A worker commit
//! takes the owner lease before pinning the publication and writing the graph;
//! a hosted commit never needs an owner lease.
//!
//! Workers of every namespace call the functions that the engine hosts in
//! `default` there. Each other graph gets a copy of the ids `default` hosts; a
//! local registration of the same id wins over it.

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    sync::{
        Arc, Mutex, OnceLock, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use dashmap::DashMap;
use iii_fx_policy::graph::{FunctionView, Snapshot, SummaryMode};
use iii_fx_policy::{CallSummary, EarnedGrade, FunctionId, ScopeLimit};
use serde_json::Value;
use uuid::Uuid;

use super::{Engine, InvocationKind};
use crate::{
    function::{FunctionsRegistry, HandlerFn},
    fx::{
        FunctionEffects, WorkerFx,
        context::FxPath,
        enforced::{ceiling_now, sealed_now},
        function_policy::ReferencePlan,
        graph::{GraphError, Namespace, NamespaceGraph, project_registration},
        refusal::{
            denial_error, explain_breach, missing_evidence, missing_feature,
            no_publication_identity,
        },
        seal::SealRegistry,
    },
    observer::ObserverRegistry,
    protocol::{DEFAULT_NAMESPACE, ErrorBody},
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
    pub publication_id: Option<Uuid>,
    pub effects: Option<Arc<FunctionEffects>>,
    pub policy: Option<Arc<ReferencePlan>>,
}

#[derive(Default)]
pub(crate) struct FxGraphs {
    // A graph update and its publication identities share one guard.
    namespaces: DashMap<String, PublishedGraph>,
    functions: Weak<FunctionsRegistry>,
    // Sticky and raised before a policy-bearing handler can become visible.
    has_policy: AtomicBool,
    // The engine's seal evidence: the Enforced grade and breach explanations.
    seals: OnceLock<SealLink>,
    // The ids `default` hosts. Written under the `default` shard; read under the
    // shard of a new graph. Never held while a shard is taken.
    engine_hosted: Mutex<EngineHosted>,
    // The last generation that `spread_engine_hosted` gave to every graph.
    spread: AtomicU64,
    // The current registration of each function that gets an ACK.
    receipts: Arc<DashMap<(String, String), Arc<super::PublicationReceipt>>>,
    pub(super) audit: super::fx_audit::Audit,
    pub(super) watch: super::fx_changed::Watch,
}

/// How long a call waits in all for the ACK of the registration it goes to, which is on its way
/// to the worker by then.
const ACKNOWLEDGED_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

/// The time of one call for [`FxGraphs::unacknowledged`] and [`FxGraphs::moved`]. It starts with
/// the first wait.
#[derive(Default)]
pub(crate) struct AckWait(Option<tokio::time::Instant>);

impl AckWait {
    fn until(&mut self) -> tokio::time::Instant {
        *self
            .0
            .get_or_insert_with(|| tokio::time::Instant::now() + ACKNOWLEDGED_WITHIN)
    }

    /// The end of the time, or `None` past it.
    fn left(&mut self) -> Option<tokio::time::Instant> {
        let until = self.until();
        (tokio::time::Instant::now() < until).then_some(until)
    }
}

/// The ids that the engine hosts in `default`, by generation. A generation
/// orders the copies of concurrent changes: a graph never takes an older one.
#[derive(Default)]
struct EngineHosted {
    generation: u64,
    ids: Arc<BTreeSet<FunctionId>>,
}

/// The namespaces whose graph a publication changed.
#[derive(Default)]
pub(super) struct Changed {
    /// The namespace of the publication.
    pub(super) own: bool,
    /// Other namespaces: the ids `default` hosts changed their calls.
    pub(super) others: Vec<String>,
}

struct SealLink {
    seals: Weak<SealRegistry>,
    workers: Weak<WorkerConnectionRegistry>,
}

struct PublishedGraph {
    graph: NamespaceGraph,
    publications: HashMap<String, Publication>,
    /// Each owner that left and still has retained nodes: its fx worker and its ceiling
    /// without a breach. A breach recorded after it left lowers them too, and its
    /// clear gives that ceiling back.
    retired: HashMap<String, Retired>,
    /// The generation of the ids of `default` that the graph has.
    engine_hosted: u64,
}

/// An owner that left, in [`PublishedGraph::retired`].
struct Retired {
    worker: (String, String),
    ceiling: EarnedGrade,
}

struct Publication {
    handler: Weak<HandlerFn>,
    // `None` means the engine published the handler itself, regardless of name.
    worker: Option<(Uuid, WorkerTransport)>,
    policy: Option<Arc<ReferencePlan>>,
}

/// Wire facts are fixed at commit under the validated owner lease. They do not
/// follow a function name (or a later feature declaration) at delivery time.
#[derive(Clone, Copy)]
pub(crate) enum WorkerTransport {
    Http,
    Regular {
        publication_supported: bool,
        publication_id: Option<Uuid>,
        context: bool,
    },
}

impl WorkerTransport {
    fn capture(p: &WorkerPublication, workers: &WorkerConnectionRegistry) -> Self {
        if p.kind == InvocationKind::External {
            return Self::Http;
        }
        let peer = workers.workers.get(&p.owner);
        let publication_supported = peer
            .as_ref()
            .is_some_and(|w| w.features.fx_publication_v1());
        Self::Regular {
            publication_supported,
            publication_id: p.publication_id.filter(|_| publication_supported),
            context: peer.as_ref().is_some_and(|w| w.features.fx_context_v1()),
        }
    }

    /// Called only for an inherited path or a policy-bearing target.
    fn check(self, id: &str, needs_context: bool) -> Result<(), ErrorBody> {
        use crate::protocol::{FEATURE_FX_CONTEXT_V1, FEATURE_FX_PUBLICATION_V1};
        let feature = match self {
            Self::Http => return Err(super::restricted_http_refusal()),
            Self::Regular { context: false, .. } if needs_context => FEATURE_FX_CONTEXT_V1,
            Self::Regular {
                publication_supported: false,
                ..
            } => FEATURE_FX_PUBLICATION_V1,
            Self::Regular {
                publication_id: None,
                ..
            } => return Err(no_publication_identity()),
            Self::Regular { .. } => return Ok(()),
        };
        Err(missing_feature(id, feature))
    }
}

/// Checks the functions of others that `view` calls, itself or through functions of the same worker.
/// One that is not there is checked when the call is made.
fn calls_of_others<'s>(
    snapshot: &'s Snapshot,
    view: &'s FunctionView,
    limit: &[ScopeLimit],
) -> Result<(), (Box<iii_fx_policy::Denial>, &'s FunctionView)> {
    let mut seen = BTreeSet::new();
    let mut next = vec![view];
    while let Some(caller) = next.pop() {
        for id in caller.own.calls.iter().chain(&caller.learned) {
            let Some(called) = snapshot.function(id).filter(|called| called.live) else {
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            if called.owner == view.owner {
                next.push(called);
            } else {
                called
                    .evaluate_entry(limit)
                    .map_err(|denial| (denial, called.as_ref()))?;
            }
        }
    }
    Ok(())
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
            retired: HashMap::new(),
            engine_hosted: 0,
        }
    }

    fn is_default(&self) -> bool {
        self.graph.namespace().as_str() == DEFAULT_NAMESPACE
    }

    /// Takes the ids of `default` at `generation`, unless it has a newer copy.
    /// Returns whether the graph changed.
    fn take_engine_hosted(&mut self, generation: u64, ids: &Arc<BTreeSet<FunctionId>>) -> bool {
        if self.is_default() || self.engine_hosted >= generation {
            return false;
        }
        self.engine_hosted = generation;
        self.graph.set_engine_hosted(Arc::clone(ids))
    }

    /// Sets the retained nodes of each retired owner to its ceiling, `unknown` while its
    /// worker is breached, and forgets owners with no node left. Returns whether any
    /// function changed.
    fn cap_retired(&mut self, seals: &SealRegistry) -> bool {
        let graph = &mut self.graph;
        self.retired.retain(|owner, _| graph.has_owner(owner));
        let mut changed = false;
        for (owner, retired) in &self.retired {
            let (namespace, worker) = &retired.worker;
            let ceiling = if seals.is_breached(namespace, worker) {
                EarnedGrade::Unknown
            } else {
                retired.ceiling
            };
            changed |= graph.set_retained_ceiling(owner, ceiling);
        }
        changed
    }

    fn is_empty(&self) -> bool {
        self.graph.is_empty() && self.publications.is_empty()
    }
}

pub(crate) enum RouteEvidence {
    /// Only for a target selected without a path; never producer provenance.
    PolicyFree,
    Hosted,
    Worker {
        owner: Uuid,
        transport: WorkerTransport,
        policy: Option<Arc<ReferencePlan>>,
        snapshot: Arc<Snapshot>,
    },
}

type Owners = DashMap<(String, String), (Uuid, InvocationKind)>;

impl FxGraphs {
    pub(super) fn new(functions: &Arc<FunctionsRegistry>) -> Self {
        Self {
            functions: Arc::downgrade(functions),
            ..Self::default()
        }
    }

    /// Links the engine's seal evidence. The first link wins; until then no
    /// connection counts as sealed and no worker as breached.
    pub(super) fn attach_seals(
        &self,
        seals: &Arc<SealRegistry>,
        workers: &Arc<WorkerConnectionRegistry>,
    ) {
        let _ = self.seals.set(SealLink {
            seals: Arc::downgrade(seals),
            workers: Arc::downgrade(workers),
        });
    }

    fn seal_link(&self) -> Option<(Arc<SealRegistry>, Arc<WorkerConnectionRegistry>)> {
        let link = self.seals.get()?;
        Some((link.seals.upgrade()?, link.workers.upgrade()?))
    }

    /// Whether the connection `owner` has a live seal now.
    fn owner_sealed(&self, owner: &Uuid) -> bool {
        self.seal_link()
            .is_some_and(|(seals, _)| sealed_now(&seals, *owner))
    }

    /// The effective ceiling of the connection `owner` (`Engine::effective_ceiling`).
    fn owner_ceiling(&self, owner: &Uuid, workers: &WorkerConnectionRegistry) -> EarnedGrade {
        match self.seal_link() {
            Some((seals, _)) => ceiling_now(&seals, workers, owner),
            None => workers
                .fx_ceiling(owner)
                .map_or(EarnedGrade::Confirmed, Into::into),
        }
    }

    /// Reads the live seal and the effective ceiling of each of `owners` again, under
    /// the graph shard that a registration commits in: neither answer can be lost to
    /// a commit at the same time. Returns whether any function changed.
    pub(super) fn sync_owners(&self, namespace: &str, owners: &[Uuid]) -> bool {
        let Some((seals, workers)) = self.seal_link() else {
            return false;
        };
        let Some(mut state) = self.namespaces.get_mut(namespace) else {
            return false;
        };
        self.note(&state);
        let mut changed = false;
        for owner in owners {
            let key = owner.to_string();
            changed |= state.graph.set_owner_seal(&key, sealed_now(&seals, *owner));
            changed |= state
                .graph
                .set_owner_ceiling(&key, ceiling_now(&seals, &workers, owner));
        }
        changed | state.cap_retired(&seals)
    }

    /// The breach of the worker that registered `id` in `snapshot`, if any. The
    /// connection of a retained node has left: its worker is the one kept when it left.
    fn breached(
        &self,
        namespace: &str,
        snapshot: &Snapshot,
        id: &FunctionId,
    ) -> Option<crate::fx::refusal::Breached> {
        let (seals, workers) = self.seal_link()?;
        let view = snapshot.function(id)?;
        let (namespace, worker) = Uuid::parse_str(&view.owner)
            .ok()
            .and_then(|owner| workers.fx_worker_of(&owner))
            .or_else(|| {
                let state = self.namespaces.get(namespace)?;
                state
                    .retired
                    .get(&view.owner)
                    .map(|retired| retired.worker.clone())
            })?;
        let unreadable = seals.breaches.breach_of(&namespace, &worker)?;
        Some(crate::fx::refusal::Breached {
            namespace,
            worker,
            unreadable,
        })
    }

    /// A graph for `namespace`, with the ids `default` hosts now. The caller
    /// holds its shard.
    fn new_graph(&self, namespace: Namespace) -> PublishedGraph {
        let mut state = PublishedGraph::new(namespace);
        let hosted = self
            .engine_hosted
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.take_engine_hosted(hosted.generation, &hosted.ids);
        state
    }

    /// Records the ids `default` hosts after a hosted mark of it changed. The
    /// caller holds the `default` shard, so generations follow the changes.
    fn record_engine_hosted(&self, state: &PublishedGraph) {
        if !state.is_default() {
            return;
        }
        let mut hosted = self
            .engine_hosted
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        hosted.generation += 1;
        hosted.ids = Arc::new(state.graph.hosted_ids().clone());
    }

    /// Gives every other graph the ids `default` hosts now. Takes one shard at
    /// a time and no shard may be held by the caller. Returns the namespaces
    /// whose graph changed.
    fn spread_engine_hosted(&self) -> Vec<String> {
        let (generation, ids) = {
            let hosted = self
                .engine_hosted
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (hosted.generation, Arc::clone(&hosted.ids))
        };
        if self.spread.load(Ordering::Acquire) >= generation {
            return Vec::new();
        }
        let mut changed = Vec::new();
        for mut state in self.namespaces.iter_mut() {
            self.note(&state);
            if state.take_engine_hosted(generation, &ids) {
                changed.push(state.key().clone());
            }
        }
        self.spread.fetch_max(generation, Ordering::AcqRel);
        changed
    }

    pub(super) fn enable_policy(&self) {
        self.has_policy.store(true, Ordering::Release);
    }

    pub(crate) fn has_policy(&self) -> bool {
        self.has_policy.load(Ordering::Acquire)
    }

    /// Used to withhold SDK-local dispatch, mocks and unchecked enqueue admission.
    pub(super) fn receipts(
        &self,
    ) -> Arc<DashMap<(String, String), Arc<super::PublicationReceipt>>> {
        self.receipts.clone()
    }

    /// What to wait for before the check of a call, when only an acknowledged registration may get
    /// it: the call is `limited`, or the function has a policy. The check comes after the wait, so
    /// it holds when the call goes out. Asked again after the wait: the function can have
    /// registered again. `None` too once `wait` is over: a call that still has no ACK is refused.
    pub(crate) fn unacknowledged(
        &self,
        namespace: &str,
        function_id: &str,
        limited: bool,
        wait: &mut AckWait,
    ) -> Option<futures::future::BoxFuture<'static, ()>> {
        let receipt = self.pending_receipt(namespace, function_id, limited)?;
        let until = wait.left()?;
        Some(Box::pin(async move {
            let _ = tokio::time::timeout_at(until, receipt.is_settled()).await;
        }))
    }

    /// Whether a call that passed its check on `handler` has to look again before it goes out:
    /// the function moved or registered again during the check, and what it has now may wait for
    /// its ACK. `false` once `wait` is over.
    pub(crate) fn moved(
        &self,
        namespace: &str,
        function_id: &str,
        limited: bool,
        handler: &Arc<HandlerFn>,
        wait: &mut AckWait,
    ) -> bool {
        if !limited && !self.has_policy() {
            return false;
        }
        // The receipt first. A registration puts its receipt in place before its handler, and
        // opens it after: with no receipt to wait for, a handler that is still there has its ACK.
        let moved = self
            .pending_receipt(namespace, function_id, limited)
            .is_some()
            || self
                .functions
                .upgrade()
                .and_then(|functions| functions.get_handler(namespace, function_id))
                .is_some_and(|current| !Arc::ptr_eq(&current, handler));
        moved && wait.left().is_some()
    }

    fn pending_receipt(
        &self,
        namespace: &str,
        function_id: &str,
        limited: bool,
    ) -> Option<Arc<super::PublicationReceipt>> {
        if !limited && !self.has_policy() {
            return None;
        }
        let key = (namespace.to_string(), function_id.to_string());
        let receipt = self.receipts.get(&key)?.clone();
        if !limited && !receipt.policy_bearing {
            return None;
        }
        super::PublicationReceipt::pending(&Some(receipt))
    }

    /// At a route seam, missing evidence for a visible handler is uncertain.
    pub(super) fn policy_bearing(&self, namespace: &str, function_id: &str) -> bool {
        self.has_policy()
            && self.functions.upgrade().is_some_and(|functions| {
                functions.with_function(namespace, function_id, |function| {
                    function.is_some_and(|function| {
                        self.namespaces
                            .get(namespace)
                            .and_then(|state| {
                                state
                                    .publications
                                    .get(function_id)
                                    .filter(|p| p.matches(&function.handler))
                                    .map(|p| p.policy.is_some())
                            })
                            .unwrap_or(true)
                    })
                })
            })
    }

    pub(super) fn unpublish(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
    ) -> Changed {
        // This callback can run under the owner CAS. Never read owners here.
        let mut changed = false;
        self.namespaces.remove_if_mut(namespace, |_, state| {
            self.note(state);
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
                    if changed {
                        self.record_engine_hosted(state);
                    }
                }
            }
            state.is_empty()
        });
        self.changed(namespace, changed)
    }

    /// The change of a publication in `namespace`, and of the other graphs when
    /// it changed what `default` hosts. No shard is held here.
    fn changed(&self, namespace: &str, own: bool) -> Changed {
        Changed {
            own,
            others: if namespace == DEFAULT_NAMESPACE {
                self.spread_engine_hosted()
            } else {
                Vec::new()
            },
        }
    }

    pub(super) fn publish(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        functions: &FunctionsRegistry,
        owners: &Owners,
        workers: &WorkerConnectionRegistry,
    ) -> Changed {
        let Ok(ns) = Namespace::new(namespace) else {
            return Changed::default();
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
        let changed = worker_changed.unwrap_or_else(|| commit(None));
        self.changed(namespace, changed)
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
            .or_insert_with(|| self.new_graph(namespace));
        self.note(&state);
        let (changed, hosted) = match (id, worker) {
            (Some(id), Some((worker, workers))) => {
                let effects = worker.effects.as_deref();
                // Read under the shard that `sync_owners` takes: no change of the
                // seal or the breach is lost between this read and the commit.
                let mut registration = project_registration(
                    id.clone(),
                    worker.owner.to_string(),
                    self.owner_ceiling(&worker.owner, workers),
                    effects.map_or(EarnedGrade::Unknown, |data| data.grade.into()),
                    effects.and_then(|data| data.list.as_deref()),
                );
                registration.sealed = self.owner_sealed(&worker.owner);
                match state.graph.register_changed(registration) {
                    Ok((_, changed)) => {
                        let hosted = state.graph.set_hosted(&id, false);
                        (hosted || changed, hosted)
                    }
                    Err(err) => {
                        tracing::warn!(namespace = %state.graph.namespace().as_str(), %function_id, %err, "fx: published registration not represented");
                        return false;
                    }
                }
            }
            (Some(id), None) => {
                let hosted = state.graph.set_hosted(&id, true);
                (hosted, hosted)
            }
            (None, _) => (false, false),
        };
        if hosted {
            self.record_engine_hosted(&state);
        }
        state.publications.insert(
            function_id.to_owned(),
            Publication {
                handler: Arc::downgrade(handler),
                worker: worker.map(|(p, workers)| (p.owner, WorkerTransport::capture(p, workers))),
                policy: worker.and_then(|(p, _)| p.policy.clone()),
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
    ) {
        use crate::function::FunctionChange;
        match change {
            FunctionChange::Registered => {
                let changed = self.commit(
                    Namespace::new(namespace).unwrap(),
                    function_id,
                    handler,
                    None,
                );
                self.changed(namespace, changed);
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
        self.selected_evidence(namespace, function_id, handler, true)
    }

    fn selected_evidence(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        needs_path_or_source: bool,
    ) -> Option<RouteEvidence> {
        let state = self.namespaces.get(namespace)?;
        let publication = state.publications.get(function_id)?;
        if !publication.matches(handler) {
            return None;
        }
        Some(match publication.worker {
            None => RouteEvidence::Hosted,
            Some(_) if !needs_path_or_source && publication.policy.is_none() => {
                RouteEvidence::PolicyFree
            }
            Some((owner, transport)) => RouteEvidence::Worker {
                transport,
                policy: publication.policy.clone(),
                owner,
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
        let link = self.seal_link();
        self.namespaces.remove_if_mut(namespace, |_, graph| {
            self.note(graph);
            match graph.graph.disconnect(&id, &owner.to_string()) {
                Ok(true) => {
                    // The connection is still registered while it releases its functions.
                    if let Some((seals, workers)) = &link
                        && let Some(worker) = workers.fx_worker_of(owner)
                    {
                        let ceiling = workers
                            .fx_ceiling(owner)
                            .map_or(EarnedGrade::Confirmed, Into::into);
                        graph
                            .retired
                            .insert(owner.to_string(), Retired { worker, ceiling });
                        graph.cap_retired(seals);
                    }
                }
                // A claim may be released before its first publication (HTTP validation).
                Ok(false) | Err(GraphError::UnknownFunction(_)) => (),
                Err(err) => {
                    tracing::warn!(%namespace, %function_id, %err, "fx: could not mark disconnect")
                }
            }
            graph.is_empty()
        });
    }

    /// The graph of a namespace as it is now, to try registrations in.
    pub(super) fn trial(&self, namespace: &str) -> Result<NamespaceGraph, String> {
        if let Some(graph) = self.namespaces.get(namespace) {
            return Ok(graph.graph.trial());
        }
        let namespace = Namespace::new(namespace).map_err(|error| error.to_string())?;
        Ok(self.new_graph(namespace).graph)
    }

    /// Called before each change of `state`, for [`Self::fx_changes`].
    fn note(&self, state: &PublishedGraph) {
        let graph = &state.graph;
        self.watch
            .note(graph.namespace().as_str(), || graph.snapshot());
    }

    /// The name of the worker on the connection `id`.
    pub(super) fn worker_name(&self, id: &Uuid) -> Option<String> {
        self.seal_link()?.1.get_worker_name(id)
    }

    pub(super) fn snapshot_of(&self, namespace: &str) -> Option<Arc<Snapshot>> {
        let state = self.namespaces.get(namespace)?;
        Some(state.graph.snapshot())
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self, namespace: &str) -> Option<Arc<crate::fx::graph::Snapshot>> {
        self.namespaces
            .get(namespace)
            .map(|graph| graph.graph.snapshot())
    }
}

/// Static checks at observe registration do not pretend to know a future payload.
/// Projection is lazy so ordinary observer deliveries keep their zero-copy path.
pub(crate) enum RouteInput<'a> {
    Static,
    Payload(&'a Value),
    Projected(&'a mut dyn FnMut(&ReferencePlan) -> Value),
}

impl RouteInput<'_> {
    /// The same input, for one more check.
    pub(crate) fn again(&mut self) -> RouteInput<'_> {
        match self {
            Self::Static => RouteInput::Static,
            Self::Payload(value) => RouteInput::Payload(value),
            Self::Projected(project) => RouteInput::Projected(&mut **project),
        }
    }
}

pub(crate) fn unresolved_reference(function_id: &str, namespace: &str) -> ErrorBody {
    ErrorBody::new(
        "FX_DENIED",
        format!(
            "A required or supplied function reference for {function_id} could not be resolved in namespace {namespace}"
        ),
    )
}

/// How long a check waits for the facts of a handler that is already visible: its registration
/// has no more to do than to store them.
const PUBLISHES_WITHIN: std::time::Duration = std::time::Duration::from_millis(100);

/// An observation can wait for a replaced or publishing endpoint, but not for
/// a settled publication that supplied no usable evidence.
pub(crate) enum EndpointEvidence {
    Pending,
    Settled(Option<RouteEvidence>),
}

impl FxGraphs {
    pub(crate) fn endpoint_evidence(
        &self,
        functions: &FunctionsRegistry,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        needs_path_or_source: bool,
    ) -> EndpointEvidence {
        functions.with_fx_marker(namespace, function_id, |current, marker| {
            if !current.is_some_and(|f| Arc::ptr_eq(&f.handler, handler)) {
                return EndpointEvidence::Pending;
            }
            let evidence =
                self.selected_evidence(namespace, function_id, handler, needs_path_or_source);
            match evidence {
                Some(route) => EndpointEvidence::Settled(Some(route)),
                None if !needs_path_or_source && marker.is_some_and(|m| !m.requires_policy) => {
                    EndpointEvidence::Settled(Some(RouteEvidence::PolicyFree))
                }
                None if marker.is_some_and(|m| m.in_progress) => EndpointEvidence::Pending,
                None => EndpointEvidence::Settled(None),
            }
        })
    }

    /// The evidence of a registration that another thread publishes: its handler is visible a few
    /// steps before its facts. `None`: it has none, or `handler` is no longer the current one.
    fn published_evidence(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        needs_path_or_source: bool,
    ) -> Option<RouteEvidence> {
        let functions = self.functions.upgrade()?;
        let until = std::time::Instant::now() + PUBLISHES_WITHIN;
        while !functions.moved_from(namespace, function_id, handler) {
            let evidence = self.endpoint_evidence(
                &functions,
                namespace,
                function_id,
                handler,
                needs_path_or_source,
            );
            match evidence {
                EndpointEvidence::Settled(evidence) => return evidence,
                EndpointEvidence::Pending if std::time::Instant::now() < until => {
                    std::thread::yield_now();
                }
                EndpointEvidence::Pending => break,
            }
        }
        None
    }

    /// Pin the checked handler to its publication. Unconfigured traffic does
    /// not acquire a graph snapshot or inspect its payload.
    pub(crate) fn check_route(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        path: Option<&FxPath>,
        input: RouteInput<'_>,
    ) -> Result<Option<FxPath>, ErrorBody> {
        if path.is_none()
            && (!self.has_policy()
                || self.functions.upgrade().is_some_and(|functions| {
                    functions.publishing_without_fx_policy(namespace, function_id, handler)
                }))
        {
            return Ok(None);
        }
        let evidence = self
            .selected_evidence(namespace, function_id, handler, path.is_some())
            .or_else(|| self.published_evidence(namespace, function_id, handler, path.is_some()));
        self.check_evidence(namespace, function_id, evidence, path, input)
    }

    pub(crate) fn check_evidence(
        &self,
        namespace: &str,
        function_id: &str,
        evidence: Option<RouteEvidence>,
        path: Option<&FxPath>,
        input: RouteInput<'_>,
    ) -> Result<Option<FxPath>, ErrorBody> {
        let unavailable = || missing_evidence(namespace, function_id);
        let (owner, transport, snapshot, policy) = match evidence.ok_or_else(unavailable)? {
            RouteEvidence::PolicyFree if path.is_none() => return Ok(None),
            RouteEvidence::PolicyFree => return Err(unavailable()),
            RouteEvidence::Hosted => {
                return Ok(path.map(|path| {
                    if super::fx_check::is_fx_check(namespace, function_id) {
                        path.clone()
                    } else {
                        path.entered(function_id, false)
                    }
                }));
            }
            RouteEvidence::Worker {
                owner,
                transport,
                snapshot,
                policy,
            } => (owner, transport, snapshot, policy),
        };
        let id = FunctionId::new(function_id).map_err(|_| unavailable())?;
        let view = snapshot
            .function(&id)
            .filter(|view| view.live && view.owner == owner.to_string())
            .ok_or_else(unavailable)?;
        let mut references = Vec::new();
        if let Some(plan) = &policy {
            let payload = match input {
                RouteInput::Static => None,
                RouteInput::Payload(value) => Some(Cow::Borrowed(value)),
                RouteInput::Projected(project) => Some(Cow::Owned(project(plan))),
            };
            if let Some(payload) = payload {
                (references, _) =
                    self.references(namespace, function_id, &snapshot, plan, &payload)?;
            }
        }
        let Some(path) = path else {
            // A marked reference still depends on this exact publication, even
            // for static observe admission, but does not mint a continuation.
            if policy.is_some() {
                transport.check(function_id, false)?;
            }
            return Ok(None);
        };
        let entered = path.entered(function_id, true);
        let mode = if path.is_entry() {
            SummaryMode::Entry
        } else {
            SummaryMode::Hop
        };
        let (effective, guard) = view.summaries_with_refs(mode, &references);
        let deny = |denial: Box<iii_fx_policy::Denial>, guarded: bool| {
            let mut error = denial_error(
                &denial,
                effective.effective_grade(),
                entered.calls(),
                snapshot.version(),
            );
            if !references.is_empty()
                && matches!(denial.reason, iii_fx_policy::Reason::UnknownFunction { .. })
            {
                // A dynamic function id is input, not a diagnostic field.
                let message = "The call chain contains an Unknown function that the current FX scope does not admit";
                error.message = message.into();
                if let Some(details) = &mut error.details {
                    details.remove("missing");
                    details.insert("missing_text".into(), Value::String(message.into()));
                    details.insert("change".into(), Value::String("Use a function with known effects. An entry under unknown in an effect set admits a direct call only, while its chain has no known effect.".into()));
                }
                return error;
            }
            let lowest = view.lowest_from(mode, guarded, &references);
            explain_breach(error, &denial, lowest, |id| {
                self.breached(namespace, &snapshot, id)
            })
        };
        let (own, others) = self.own_limit(&owner, path.as_ref());
        // What a payload names is not the code of the worker.
        let (own, others) = match own {
            Some(own) if references.is_empty() => (Some(own), Cow::Owned(others)),
            _ => (None, Cow::Borrowed(path.as_ref())),
        };
        iii_fx_policy::evaluate(&others, &effective).map_err(|d| deny(d, false))?;
        if !std::ptr::eq(effective.as_ref(), guard.as_ref()) {
            iii_fx_policy::evaluate(&others, &guard).map_err(|d| deny(d, true))?;
        }
        if let (Some(own), SummaryMode::Entry) = (own, mode) {
            calls_of_others(&snapshot, view, std::slice::from_ref(own)).map_err(
                |(denial, called)| {
                    let calls = [entered.calls(), &[called.function_id.to_string()]].concat();
                    let grade = called.entry.effective_grade();
                    denial_error(&denial, grade, &calls, snapshot.version())
                },
            )?;
        }
        transport.check(function_id, true)?;
        Ok(Some(entered))
    }

    /// The limit in `path` of the worker that owns the function, and the other ones. A limit says
    /// what a worker may reach in others. Its own function stays its own code when the call of it
    /// goes over the mesh, as for an observer.
    fn own_limit<'p>(
        &self,
        owner: &Uuid,
        path: &'p [ScopeLimit],
    ) -> (Option<&'p ScopeLimit>, Vec<ScopeLimit>) {
        let limit = self
            .seal_link()
            .and_then(|(_, workers)| workers.fx_scope(owner).flatten());
        let own = limit.and_then(|limit| path.iter().find(|scope| **scope == *limit));
        let others = match own {
            Some(own) => path.iter().filter(|scope| *scope != own).cloned().collect(),
            None => Vec::new(),
        };
        (own, others)
    }

    /// The functions that `payload` names in its marked fields, and those of them that the engine
    /// serves itself.
    fn references<'s>(
        &self,
        namespace: &str,
        function_id: &str,
        snapshot: &'s Arc<Snapshot>,
        plan: &ReferencePlan,
        payload: &Value,
    ) -> Result<(Vec<&'s FunctionView>, Vec<FunctionId>), ErrorBody> {
        let unresolved = || unresolved_reference(function_id, namespace);
        let mut ids = Vec::new();
        plan.resolve(payload, &mut ids).map_err(|()| unresolved())?;
        let (mut served, mut hosted) = (Vec::new(), Vec::new());
        for reference in ids {
            let id = FunctionId::new(reference).map_err(|_| unresolved())?;
            match self.reference_is_hosted(namespace, &id, snapshot) {
                Some(true) => hosted.push(id),
                Some(false) => {
                    served.push(snapshot.function(&id).ok_or_else(unresolved)?.as_ref());
                }
                None => return Err(unresolved()),
            }
        }
        Ok((served, hosted))
    }

    /// What a call with this payload can touch, and the functions in it that the engine serves
    /// itself: nobody says what those do. A call is never decided on this alone.
    pub(super) fn reach(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        payload: &Value,
    ) -> Result<(Option<CallSummary>, Vec<FunctionId>), ErrorBody> {
        let unavailable = || missing_evidence(namespace, function_id);
        let id = FunctionId::new(function_id).map_err(|_| unavailable())?;
        let evidence = self
            .selected_evidence(namespace, function_id, handler, true)
            .or_else(|| self.published_evidence(namespace, function_id, handler, true));
        let (owner, snapshot, policy) = match evidence.ok_or_else(unavailable)? {
            RouteEvidence::Hosted => return Ok((None, vec![id])),
            RouteEvidence::PolicyFree => return Err(unavailable()),
            RouteEvidence::Worker {
                owner,
                snapshot,
                policy,
                ..
            } => (owner, snapshot, policy),
        };
        let view = snapshot
            .function(&id)
            .filter(|view| view.live && view.owner == owner.to_string())
            .ok_or_else(unavailable)?;
        let (served, hosted) = match &policy {
            Some(plan) => self.references(namespace, function_id, &snapshot, plan, payload)?,
            None => Default::default(),
        };
        let (entry, _) = view.summaries_with_refs(SummaryMode::Entry, &served);
        Ok((Some(entry.into_owned()), hosted))
    }

    /// Look up the exact function in the same namespace, not a retained or
    /// declared graph node. The lock order is registry -> graph, as in commit.
    /// If a concurrent change invalidated the snapshot, refuse rather than
    /// combining views from different generations.
    fn reference_is_hosted(
        &self,
        namespace: &str,
        id: &FunctionId,
        snapshot: &Arc<Snapshot>,
    ) -> Option<bool> {
        self.functions
            .upgrade()?
            .with_function(namespace, id.as_str(), |function| {
                let function = function?;
                let state = self.namespaces.get(namespace)?;
                let publication = state.publications.get(id.as_str())?;
                if !publication.matches(&function.handler)
                    || !Arc::ptr_eq(snapshot, &state.graph.snapshot())
                {
                    return None;
                }
                match publication.worker {
                    None if snapshot.is_hosted(id) => Some(true),
                    Some((owner, _))
                        if snapshot
                            .function(id)
                            .is_some_and(|view| view.live && view.owner == owner.to_string()) =>
                    {
                        Some(false)
                    }
                    _ => None,
                }
            })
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
    graphs: &FxGraphs,
    namespace: &str,
) {
    if !workers.has_fx_scope() && !graphs.has_policy() {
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
    /// The owner of `function_id` while `handler` is its current handler: `None` when another
    /// handler, or none, holds the id now, and `Some(None)` when no worker owns it. Read under
    /// the key's publication gate, which a registration holds from its claim to its handler,
    /// so the owner and the handler are of one publication.
    pub(crate) fn current_handler_owner(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
    ) -> Option<Option<Uuid>> {
        let request = super::PublicationRequest::new(
            &self.publication_gates,
            (namespace.to_owned(), function_id.to_owned()),
        );
        let _mutation = request.gate.lock_mutation();
        // Publication lock order: owner, then registry.
        let owner = self.function_owners.get(&request.key).map(|lease| lease.0);
        self.functions
            .with_function(namespace, function_id, |current| {
                current
                    .is_some_and(|current| Arc::ptr_eq(&current.handler, handler))
                    .then_some(owner)
            })
    }

    /// The grade that the graph counts now for the worker function `function_id` with
    /// `handler`: its run grade, so a null list or an item the check cannot read is
    /// `unknown` here as for every effect set. `None` without a live node of it. `enforced`
    /// only while the owner's lease is live now: the snapshot keeps it until the watcher's
    /// sync.
    pub(crate) fn fx_run_grade(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
    ) -> Option<EarnedGrade> {
        let Some(RouteEvidence::Worker {
            owner, snapshot, ..
        }) = self
            .fx_graphs
            .selected_evidence(namespace, function_id, handler, true)
        else {
            return None;
        };
        let id = FunctionId::new(function_id).ok()?;
        snapshot
            .function(&id)
            .filter(|view| view.live && view.owner == owner.to_string())
            .map(|view| match view.run_grade() {
                EarnedGrade::Enforced if !sealed_now(&self.fx_seal, owner) => {
                    EarnedGrade::Confirmed
                }
                grade => grade,
            })
    }

    /// The body of [`Engine::sync_fx_seal`]: the live seal and the effective ceiling of
    /// each of `owners` again, then the observers of `namespace`.
    pub(crate) fn fx_sync_owners(&self, namespace: &str, owners: &[Uuid]) {
        // A sync comes before any seal is live or any worker is breached at run
        // time. Linking here is early enough for both.
        self.fx_graphs
            .attach_seals(&self.fx_seal, &self.worker_registry);
        self.fx_graphs.sync_owners(namespace, owners);
        refresh_namespace(
            &self.observers,
            &self.worker_registry,
            &self.fx_graphs,
            namespace,
        );
    }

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
            if let Some(mut graph) = self.fx_graphs.namespaces.get_mut(&namespace) {
                self.fx_graphs.note(&graph);
                // Read the current ceiling inside the shard used by register:
                // neither a publication nor a second setter can revert it.
                graph
                    .graph
                    .set_owner_ceiling(&worker_id.to_string(), self.effective_ceiling(worker_id))
            } else {
                false
            }
        };
        if changed {
            refresh_namespace(
                &self.observers,
                &self.worker_registry,
                &self.fx_graphs,
                &namespace,
            );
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
            self.fx_graphs.note(&graph);
            graph
                .graph
                .learn_owned(&lease.0.to_string(), &caller, &callee, foreign)
                && foreign.is_none()
        };
        // A new local dependency can add a covered connection, replacing the
        // (possibly higher-grade) proof required for absence of connections.
        if changed_local {
            refresh_namespace(
                &self.observers,
                &self.worker_registry,
                &self.fx_graphs,
                &caller_ns,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::function::{Function, FunctionResult};
    use serde_json::{Value, json};

    /// Concurrent spreads can arrive out of order: a graph keeps the newest copy,
    /// and `default` never takes one.
    #[test]
    fn a_graph_never_takes_an_older_copy_of_the_engine_hosted_ids() {
        let id = |value| FunctionId::new(value).unwrap();
        let mut state = PublishedGraph::new(Namespace::new("shop").unwrap());
        let calls = [json!({"kind": "call", "function": "configuration::get"})];
        let registration = project_registration(
            id("app::run"),
            "owner".into(),
            EarnedGrade::Confirmed,
            EarnedGrade::Confirmed,
            Some(&calls[..]),
        );
        state.graph.register(registration).unwrap();
        let newer = Arc::new(BTreeSet::from([id("configuration::get")]));
        let older = Arc::default();
        let unknown = |state: &PublishedGraph| {
            state
                .graph
                .snapshot()
                .function(&id("app::run"))
                .unwrap()
                .entry
                .unknown()
                .to_vec()
        };
        assert!(state.take_engine_hosted(2, &newer));
        assert!(unknown(&state).is_empty());
        assert!(!state.take_engine_hosted(1, &older));
        assert!(!state.take_engine_hosted(2, &older));
        assert!(unknown(&state).is_empty());
        assert!(state.take_engine_hosted(3, &older));
        assert_eq!(unknown(&state), [id("configuration::get")]);

        let mut default = PublishedGraph::new(Namespace::new(DEFAULT_NAMESPACE).unwrap());
        assert!(!default.take_engine_hosted(4, &newer));
    }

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
            "allowed_effects": [{"name": "reader", "grade": "declared", "effects": {"read": "all", "connects": "all"}}]
        }))
        .unwrap();
        engine
            .fx_graphs
            .check_route(
                NS,
                ID,
                &function.handler,
                Some(&FxPath::root(&scope)),
                RouteInput::Static,
            )
            .unwrap();
        assert!(matches!(
            function.call_handler(None, Value::Null, None).await,
            FunctionResult::Success(Some(value)) if value == json!("new")
        ));
    }
}
