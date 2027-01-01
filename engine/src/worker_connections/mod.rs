// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

pub mod traits;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    str::FromStr,
    sync::{
        Arc, RwLock as StdRwLock,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
};

use dashmap::DashMap;
use jiff::Timestamp;
use opentelemetry::KeyValue;
use tokio::sync::{Notify, RwLock, mpsc, watch};
use uuid::Uuid;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    engine::Outbound,
    protocol::{
        DEFAULT_NAMESPACE, FEATURE_LARGE_MESSAGES_V1, FEATURE_LOCAL_DISPATCH_V1,
        FEATURE_OBSERVE_CAPTURE, FEATURE_OBSERVE_V1, FEATURE_OBSERVE_V2, effective_namespace,
    },
    workers::{observability::metrics::get_engine_metrics, worker::rbac_session::Session},
};

#[derive(Clone, Deserialize, Serialize, Default, JsonSchema)]
pub struct WorkerConnectionTelemetryMeta {
    pub language: Option<String>,
    pub project_name: Option<String>,
    pub framework: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RuntimeWorkerInfo {
    pub id: String,
    pub name: String,
    /// One-line summary of what this builtin worker does, sourced from its
    /// `WorkerRegistration`. Surfaces in `engine::workers::list` / `info`.
    pub description: Option<String>,
    pub worker_type: String,
    pub connected_at: Timestamp,
    pub function_ids: Vec<String>,
    pub internal: bool,
}

impl std::fmt::Debug for WorkerConnectionTelemetryMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerConnectionTelemetryMeta")
            .field("language", &self.language)
            .field("project_name", &self.project_name)
            .field("framework", &self.framework)
            .finish()
    }
}

#[derive(Default)]
pub struct WorkerConnectionRegistry {
    pub workers: Arc<DashMap<Uuid, WorkerConnection>>,
    has_fx_scope: AtomicBool,
}

impl WorkerConnectionRegistry {
    pub fn new() -> Self {
        Self {
            workers: Arc::new(DashMap::new()),
            has_fx_scope: AtomicBool::new(false),
        }
    }

    pub fn get_worker(&self, id: &Uuid) -> Option<WorkerConnection> {
        self.workers.get(id).map(|w| w.value().clone())
    }

    pub(crate) fn has_fx_scope(&self) -> bool {
        self.has_fx_scope.load(Ordering::Acquire)
    }

    /// Installs the fx of a sealed run on `worker` before it is registered here and
    /// reads its first frame.
    pub(crate) fn install_sealed_fx(&self, worker: &mut WorkerConnection) -> Result<(), String> {
        let Some(bond) = worker.fx_seal.clone() else {
            return Ok(());
        };
        let Some(fx) = bond.fx.clone() else {
            return Ok(());
        };
        if let Some(scope) = fx.scope(Some(&bond.worker), &worker.id.to_string())? {
            self.has_fx_scope.store(true, Ordering::Release);
            worker.fx_scope.current.store(Some(Arc::new(scope)));
        }
        worker.fx = Some(fx);
        Ok(())
    }

    /// The limits that a worker was added with hold from its first frame, whatever it says later.
    pub(crate) fn install_identity_fx(&self, worker: &mut WorkerConnection) -> Result<(), String> {
        let Some(identity) = worker
            .session
            .as_ref()
            .and_then(|session| session.standing.identity())
            .filter(|_| worker.fx_seal.is_none())
            .cloned()
        else {
            return Ok(());
        };
        let Some(fx) = identity.fx.clone() else {
            return Ok(());
        };
        if let Some(scope) = fx.scope(Some(&identity.worker), &worker.id.to_string())? {
            self.has_fx_scope.store(true, Ordering::Release);
            worker.fx_scope.current.store(Some(Arc::new(scope)));
        }
        worker.fx = Some(fx);
        Ok(())
    }

    /// The outer option distinguishes a disconnected creator from a live one
    /// without an effect set; neither path has to clone a full WorkerConnection.
    pub(crate) fn fx_scope(&self, id: &Uuid) -> Option<Option<Arc<iii_fx_policy::ScopeLimit>>> {
        self.workers
            .get(id)
            .map(|worker| worker.fx_scope.current.load_full())
    }

    /// Name-only lookup. Avoids cloning the whole `WorkerConnection`
    /// (function-id sets, telemetry, session) when callers just attribute
    /// ownership by name.
    pub fn get_worker_name(&self, id: &Uuid) -> Option<String> {
        self.workers.get(id).and_then(|w| w.value().name.clone())
    }

    /// The (namespace, worker name) whose fx state applies to connection `id`: the bound run
    /// for a sealed connection, else what it registered with.
    pub(crate) fn fx_worker_of(&self, id: &Uuid) -> Option<(String, String)> {
        fx_worker_key(self.workers.get(id)?.value())
    }

    /// The connections whose fx state is the one of (`namespace`, `worker`), sealed or not.
    pub(crate) fn fx_owners_of(&self, namespace: &str, worker: &str) -> Vec<Uuid> {
        let mut owners: Vec<Uuid> = self
            .workers
            .iter()
            .filter(|entry| {
                fx_worker_key(entry.value())
                    .is_some_and(|(ns, name)| ns == namespace && name == worker)
            })
            .map(|entry| *entry.key())
            .collect();
        owners.sort();
        owners
    }

    /// Effective namespace of a connection: the namespace it registered with,
    /// or [`DEFAULT_NAMESPACE`] when it sent none (or is unknown).
    pub fn get_namespace(&self, id: &Uuid) -> String {
        self.workers
            .get(id)
            .map(|w| effective_namespace(&w.value().namespace).to_string())
            .unwrap_or_else(|| DEFAULT_NAMESPACE.to_string())
    }

    pub fn register_worker(&self, worker: WorkerConnection) {
        let ip_address = worker.session.as_ref().map(|s| s.ip_address.as_str());
        tracing::info!(
            worker_id = %worker.id,
            ip_address = ?ip_address,
            "Worker registered"
        );
        self.workers.insert(worker.id, worker);
        let count = self.workers.len() as i64;

        // Update metrics
        let metrics = get_engine_metrics();
        metrics.workers_active.record(count, &[]);
        metrics.workers_spawns_total.add(1, &[]);

        // Update accumulator for readable metrics
        let acc = crate::workers::observability::metrics::get_metrics_accumulator();
        acc.workers_spawns
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        crate::workers::telemetry::collector::track_peak_workers(count as u64);
    }

    pub fn unregister_worker(&self, worker_id: &Uuid) {
        let (ip_address, pid) = self
            .workers
            .get(worker_id)
            .map(|w| (w.session.as_ref().map(|s| s.ip_address.clone()), w.pid))
            .unwrap_or((None, None));

        tracing::info!(
            worker_id = %worker_id,
            ip_address = ?ip_address,
            pid = ?pid,
            "Worker unregistered"
        );

        self.workers.remove(worker_id);
        let count = self.workers.len() as i64;

        // Update metrics
        let metrics = get_engine_metrics();
        metrics.workers_active.record(count, &[]);
        metrics.workers_deaths_total.add(1, &[]);

        // Update accumulator for readable metrics
        let acc = crate::workers::observability::metrics::get_metrics_accumulator();
        acc.workers_deaths
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn list_workers(&self) -> Vec<WorkerConnection> {
        self.workers
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    /// Stores the metadata from `engine::workers::register` and sets the
    /// connection's receive limit from it and from the connection's declared
    /// features, which [`Self::set_worker_features`] must store first.
    #[allow(clippy::too_many_arguments)]
    pub fn update_worker_metadata(
        &self,
        worker_id: &Uuid,
        runtime: String,
        version: Option<String>,
        name: Option<String>,
        description: Option<String>,
        os: Option<String>,
        telemetry: Option<WorkerConnectionTelemetryMeta>,
        pid: Option<u32>,
        isolation: Option<String>,
        namespace: Option<String>,
    ) {
        if let Some(mut worker) = self.workers.get_mut(worker_id) {
            let (limit, requires_upgrade) = crate::workers::worker::receive_message_limit(
                Some(&runtime),
                version.as_deref(),
                &worker.features,
            );
            worker.receive_message_limit.store(limit, Ordering::Relaxed);
            worker
                .receive_limit_requires_upgrade
                .store(requires_upgrade, Ordering::Relaxed);
            *worker
                .receive_sdk_version
                .write()
                .unwrap_or_else(|error| error.into_inner()) = version.clone();
            worker.runtime = Some(runtime);
            worker.version = version;
            if name.is_some() {
                worker.name = name;
            }
            if description.is_some() {
                worker.description = description;
            }
            if os.is_some() {
                worker.os = os;
            }
            worker.telemetry = telemetry;
            if pid.is_some() {
                worker.pid = pid;
            }
            if isolation.is_some() {
                worker.isolation = isolation;
            }
            if namespace.is_some() {
                worker.namespace = namespace;
            }
        }
    }

    /// Records the `fx` that `worker_id` sent on `engine::workers::register`.
    pub(crate) fn set_worker_fx(
        &self,
        worker_id: &Uuid,
        fx: crate::fx::WorkerFx,
        scope: Option<iii_fx_policy::ScopeLimit>,
    ) -> Option<Arc<WorkerFxScope>> {
        let mut worker = self.workers.get_mut(worker_id)?;
        let current = worker.fx.as_ref().and_then(|old| old.ceiling);
        // A sealed run's operator fx holds: the guest's fx only lowers it.
        // So do the limits that a worker was added with.
        let armed = match &worker.fx_seal {
            Some(bond) => bond.fx.clone(),
            None => worker
                .session
                .as_ref()
                .and_then(|session| session.standing.identity())
                .and_then(|identity| identity.fx.clone()),
        };
        let armed_effect_sets = armed
            .as_ref()
            .is_some_and(|fx| fx.allowed_effects.is_some());
        let (mut fx, scope) = crate::fx::seal::combine(armed.as_ref(), fx, scope, current);
        // Updating effect sets does not lift an existing ceiling, or vice versa.
        fx.ceiling = fx.ceiling.or(current);
        let installed = if let Some(scope) = scope {
            self.has_fx_scope.store(true, Ordering::Release);
            worker.fx_scope.current.store(Some(Arc::new(scope)));
            Some(worker.fx_scope.clone())
        } else if armed_effect_sets {
            // The armed scope, installed before the first frame, is the limit: the
            // announcement is admitted under it.
            Some(worker.fx_scope.clone())
        } else {
            if let Some(old) = &worker.fx {
                fx.allowed_effects.clone_from(&old.allowed_effects);
            }
            None
        };
        worker.fx = Some(fx);
        installed
    }

    /// The ceiling of `worker_id` (iii fx), when it has one. Nobody vouches for a connection with
    /// no identity: what it says of itself stays its own word, under any policy of the mesh.
    pub fn fx_ceiling(&self, worker_id: &Uuid) -> Option<crate::fx::Grade> {
        let worker = self.workers.get(worker_id)?;
        let sent = worker.fx.as_ref().and_then(|fx| fx.ceiling);
        let stranger = worker
            .session
            .as_ref()
            .is_some_and(|session| session.standing.is_stranger());
        if !stranger {
            return sent;
        }
        let word = crate::fx::Grade::SelfDeclared;
        Some(sent.map_or(word, |sent| sent.min(word)))
    }

    /// Records the protocol features `worker_id` declared on
    /// `engine::workers::register`. Every clone of the connection sees them.
    /// Returns whether the declaration was kept ([`WorkerFeatures::set`]).
    pub fn set_worker_features(&self, worker_id: &Uuid, features: &[String]) -> bool {
        self.workers
            .get(worker_id)
            .is_some_and(|worker| worker.features.set(features))
    }

    pub fn update_worker_status(&self, worker_id: &Uuid, status: WorkerConnectionStatus) {
        if let Some(mut worker) = self.workers.get_mut(worker_id) {
            worker.status = status;
        }

        // Update metrics - count workers for each status
        let mut status_counts = std::collections::HashMap::new();
        for w in self.workers.iter() {
            *status_counts.entry(w.value().status).or_insert(0i64) += 1;
        }

        let metrics = get_engine_metrics();
        for (st, count) in status_counts {
            metrics
                .workers_by_status
                .record(count, &[KeyValue::new("status", st.as_str())]);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum WorkerConnectionStatus {
    #[default]
    Connected,
    Available,
    Busy,
    Disconnected,
}

impl WorkerConnectionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            WorkerConnectionStatus::Connected => "connected",
            WorkerConnectionStatus::Available => "available",
            WorkerConnectionStatus::Busy => "busy",
            WorkerConnectionStatus::Disconnected => "disconnected",
        }
    }
}

impl FromStr for WorkerConnectionStatus {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_lowercase().as_str() {
            "available" => WorkerConnectionStatus::Available,
            "busy" => WorkerConnectionStatus::Busy,
            "disconnected" => WorkerConnectionStatus::Disconnected,
            _ => WorkerConnectionStatus::Connected,
        })
    }
}

/// Protocol features a connection declared on `engine::workers::register`
/// (protocol.md §1). Empty until then, and for SDKs older than 0.25.
///
/// Shared by every clone of the connection: `engine::workers::register` writes
/// through the registry's copy while `router_msg` and `cleanup_worker` hold the
/// snapshot taken at connect time, and both must see the same answer.
///
/// Set once: the first declaration that lists any feature fixes
/// them; later ones are ignored. The list and the flags the engine acts on are
/// written together, and reading a flag is one atomic load.
#[derive(Debug, Default)]
pub struct WorkerFeatures {
    declared: std::sync::OnceLock<DeclaredFeatures>,
}

#[derive(Debug)]
struct DeclaredFeatures {
    list: Vec<String>,
    observe_v1: bool,
    observe_v2: bool,
    observe_capture: bool,
    local_dispatch_v1: bool,
    large_messages_v1: bool,
    fx_context_v1: bool,
    fx_publication_v1: bool,
}

impl WorkerFeatures {
    /// Features kept per connection.
    pub const MAX_FEATURES: usize = 32;
    /// Longest feature name kept.
    pub const MAX_FEATURE_LEN: usize = 64;

    /// Records the declared features. Returns whether this declaration was
    /// kept: `false` when it lists none, or when an earlier one already fixed
    /// them. Names longer than [`Self::MAX_FEATURE_LEN`] are dropped and at
    /// most [`Self::MAX_FEATURES`] are kept.
    pub fn set(&self, features: &[String]) -> bool {
        let list: Vec<String> = features
            .iter()
            .filter(|feature| !feature.is_empty() && feature.len() <= Self::MAX_FEATURE_LEN)
            .take(Self::MAX_FEATURES)
            .cloned()
            .collect();
        if list.is_empty() {
            return false;
        }
        let has = |name: &str| list.iter().any(|feature| feature == name);
        let observe_v2 = has(FEATURE_OBSERVE_V2);
        let declared = DeclaredFeatures {
            observe_v1: observe_v2 || has(FEATURE_OBSERVE_V1),
            observe_v2,
            observe_capture: has(FEATURE_OBSERVE_CAPTURE),
            local_dispatch_v1: has(FEATURE_LOCAL_DISPATCH_V1),
            large_messages_v1: has(FEATURE_LARGE_MESSAGES_V1),
            fx_context_v1: has(crate::protocol::FEATURE_FX_CONTEXT_V1),
            fx_publication_v1: has(crate::protocol::FEATURE_FX_PUBLICATION_V1),
            list,
        };
        self.declared.set(declared).is_ok()
    }

    /// The connection speaks observe: the engine may push the observe
    /// messages to it. `observe.v2` includes it.
    pub fn observe_v1(&self) -> bool {
        self.declared.get().is_some_and(|d| d.observe_v1)
    }

    /// The connection runs the match and deliver hooks of the functions it
    /// hosts: its `invocationresult` to each routed call names the observers
    /// a match hook matched (`matched`), or says that a deliver hook
    /// delivered the call (`delivered`), and the engine evaluates the
    /// observers' filters (decision 55).
    pub fn observe_v2(&self) -> bool {
        self.declared.get().is_some_and(|d| d.observe_v2)
    }

    /// The connection reads the outcomes an observer fires on from `fires_on`
    /// in its announcement: it gets no legacy `on`.
    pub fn observe_capture(&self) -> bool {
        self.declared.get().is_some_and(|d| d.observe_capture)
    }

    pub(crate) fn fx_context_v1(&self) -> bool {
        self.declared.get().is_some_and(|f| f.fx_context_v1)
    }

    pub(crate) fn fx_publication_v1(&self) -> bool {
        self.declared.get().is_some_and(|f| f.fx_publication_v1)
    }

    pub fn local_dispatch_v1(&self) -> bool {
        self.declared.get().is_some_and(|d| d.local_dispatch_v1)
    }

    /// The connection receives JSON messages up to 64 MiB.
    pub fn large_messages_v1(&self) -> bool {
        self.declared.get().is_some_and(|d| d.large_messages_v1)
    }

    /// The list as kept, unknown features included.
    pub fn declared(&self) -> Vec<String> {
        self.declared
            .get()
            .map(|d| d.list.clone())
            .unwrap_or_default()
    }
}

/// `(function, worker that serves it)`, for each function a connection was refused.
pub type RefusedFunctions = Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

/// Connection-local delivery IDs. A generation distinguishes a replacement
/// from the call whose completion or teardown is still unwinding.
#[derive(Default)]
pub struct InvocationIndex<T = Option<u64>>(std::sync::Mutex<std::collections::HashMap<Uuid, T>>);
impl<T> InvocationIndex<T> {
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<Uuid, T>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Snapshot for diagnostics; no synchronous lock escapes the call.
    pub async fn read(&self) -> HashSet<Uuid> {
        self.lock().keys().copied().collect()
    }
}

/// The abandoned deliveries that a connection keeps, all of them of observers. 1,024 take less
/// than 256 kB, and are more than the handlers that one process usually runs past their timeout.
pub(crate) const MAX_GIVEN_UP: usize = 1024;

/// A delivery that a connection runs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Execution {
    pub generation: Option<u64>,
    /// It went out with FX limits.
    pub limited: bool,
    /// The engine does not wait for its answer any more, and its handler can still run. Only for
    /// an id that the engine made, as for an observer: an id of the caller stays in use.
    pub abandoned: bool,
    /// The calls in the name of its handler, from any connection, that had FX limits and came to
    /// this connection. Late code of such a call names the same parent as a function that the
    /// worker calls itself.
    pub limited_below: u32,
    /// The delivery, with its generation, whose `limited_below` counts this one.
    pub above: Option<(Uuid, Option<u64>)>,
}

#[derive(Default)]
pub(crate) struct PendingRequests {
    by_request: std::collections::HashMap<Uuid, Vec<(Uuid, u64)>>,
}

impl PendingRequests {
    pub(crate) fn insert(&mut self, request: Uuid, delivery: Uuid, generation: u64) {
        self.by_request
            .entry(request)
            .or_default()
            .push((delivery, generation));
    }

    pub(crate) fn remove(&mut self, request: &Uuid, generation: u64) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.by_request.entry(*request)
        {
            entry.get_mut().retain(|&(_, g)| g != generation);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }

    pub(crate) fn deliveries(&self, request: &Uuid) -> &[(Uuid, u64)] {
        self.by_request.get(request).map_or(&[], Vec::as_slice)
    }
}

fn fx_worker_key(worker: &WorkerConnection) -> Option<(String, String)> {
    if let Some(bond) = &worker.fx_seal {
        return Some((bond.namespace.clone(), bond.worker.clone()));
    }
    let name = worker.name.clone()?;
    Some((effective_namespace(&worker.namespace).to_string(), name))
}

/// What a connection registered, by id, in bytes.
#[derive(Default)]
pub(crate) struct Registered {
    sizes: HashMap<String, usize>,
    bytes: usize,
}

impl Registered {
    /// Counts `id` with `bytes`, or not at all: what it had.
    pub(crate) fn set(&mut self, id: &str, bytes: Option<usize>) -> Option<usize> {
        let had = match bytes {
            Some(bytes) => {
                self.bytes += bytes;
                self.sizes.insert(id.to_owned(), bytes)
            }
            None => self.sizes.remove(id),
        };
        self.bytes -= had.unwrap_or(0);
        had
    }

    /// How many functions, and how many bytes.
    pub(crate) fn amount(&self) -> (usize, usize) {
        (self.sizes.len(), self.bytes)
    }
}

#[derive(Clone)]
pub struct WorkerConnection {
    registered: Arc<std::sync::Mutex<Registered>>,
    pub id: Uuid,
    pub channel: mpsc::Sender<Outbound>,
    pub function_ids: Arc<RwLock<HashSet<String>>>,
    pub external_function_ids: Arc<RwLock<HashSet<String>>>,
    pub invocations: Arc<InvocationIndex>,
    /// Reply-refusal accounting only. Track unobserved requests too, since
    /// they can make an observed request with the same ID ambiguous.
    pending_requests: Arc<std::sync::Mutex<PendingRequests>>,
    /// Deliveries actually sent to this connection, including calls whose caller left.
    /// Mutate under the pending index lock, always acquired first.
    pub(crate) executions: Arc<InvocationIndex<Execution>>,
    /// The abandoned `executions`, oldest first. Lock it after them.
    given_up: Arc<std::sync::Mutex<VecDeque<Uuid>>>,
    pub runtime: Option<String>,
    pub version: Option<String>,
    pub connected_at: Timestamp,
    pub name: Option<String>,
    /// One-line summary reported by the worker via `engine::workers::register`.
    pub description: Option<String>,
    pub os: Option<String>,
    pub status: WorkerConnectionStatus,
    pub telemetry: Option<WorkerConnectionTelemetryMeta>,
    pub pid: Option<u32>,
    pub isolation: Option<String>,
    /// iii fx: the `fx` sent on `engine::workers::register`. Its ceiling caps
    /// the grade of each function of the worker. `None`: no ceiling.
    pub fx: Option<crate::fx::WorkerFx>,
    /// The live policy of this connection, shared by already-cloned handles.
    pub(crate) fx_scope: Arc<WorkerFxScope>,
    /// Namespace this connection registered with, reported via
    /// `engine::workers::register`. `None` means the worker sent no namespace
    /// and is treated as [`DEFAULT_NAMESPACE`] — read it through
    /// [`WorkerConnectionRegistry::get_namespace`] rather than directly.
    pub namespace: Option<String>,
    /// Namespace promised in this socket's upgrade. Not a grant or a name lease.
    pub(crate) handshake_namespace: Option<Arc<str>>,
    /// Cached maximum serialized JSON envelope accepted by this connection.
    pub receive_message_limit: Arc<AtomicUsize>,
    /// Whether a size rejection should recommend upgrading an unknown/old SDK.
    pub receive_limit_requires_upgrade: Arc<AtomicBool>,
    /// Shared with the connection writer for size-rejection diagnostics.
    pub receive_sdk_version: Arc<StdRwLock<Option<String>>>,
    pub session: Option<Arc<Session>>,
    /// Signaled when a reconnecting successor of this worker reattaches
    /// (`Message::Reattach`): the connection's read loop must exit (its exit
    /// path runs the connection's cleanup). Shared across clones so the
    /// registry's copy can wake the socket task.
    pub evict: Arc<Notify>,
    /// The connection's socket writer task, set by `handle_worker`, so
    /// [`Self::end_session`] can stop it even while it is stuck on a peer
    /// that stopped reading.
    pub(crate) writer: Arc<std::sync::OnceLock<tokio::task::AbortHandle>>,
    /// True once a `handle_worker` read loop services this connection — i.e.
    /// `evict` has a listener whose exit path will run the cleanup. Reattach
    /// uses this to choose between "evict and await the reader's own
    /// cleanup" and "no reader: clean up directly".
    pub has_reader: Arc<AtomicBool>,
    /// Claimed (swap to true) by the single caller that runs this
    /// connection's teardown; later callers await `cleanup_done` instead of
    /// returning early, so `cleanup_worker` returning always means the
    /// teardown has COMPLETED.
    pub cleanup_claimed: Arc<AtomicBool>,
    /// Calls on their way to this connection and not in [`Self::invocations`] yet: they wait
    /// for room in its queue.
    pub(crate) calls_queueing: Arc<AtomicUsize>,
    /// Flips to true when the connection's teardown has completed.
    /// `subscribe()` + `wait_for(|d| *d)` to await it.
    pub cleanup_done: Arc<watch::Sender<bool>>,
    /// Per-connection secret, sent to the worker only over its own socket
    /// (in `WorkerRegistered`). A reconnecting successor must present it in
    /// `Message::Reattach` to retire this connection: worker ids alone are
    /// public (`engine::workers::list`, `engine::on-workers-changed`) and
    /// must not suffice to evict a live worker.
    pub reattach_token: Uuid,
    /// Protocol features declared on `engine::workers::register`.
    pub features: Arc<WorkerFeatures>,
    pub(crate) fx_bindings: crate::fx::context::FxBindings,
    /// iii fx: the sealed run this connection is bound to, by its run token on the
    /// sealed listener. Set before the first frame, never changed.
    pub fx_seal: Option<Arc<crate::fx::seal::SealBond>>,
    /// The engine of an `fx::check` only: the connection has the token of the check, so it is
    /// the check's client or its adapter. Set before the first frame, never changed.
    pub fx_check_client: bool,
    /// A handover gave this connection's name to another: it stays only to be stopped.
    pub replaced: Arc<AtomicBool>,
    /// It has its name because a handover moved it here.
    pub took_over: Arc<AtomicBool>,
    /// Functions it registered and the engine refused, with the worker that serves each.
    pub refused_functions: RefusedFunctions,
    /// The removed message types (`REMOVED_MESSAGES` in the engine) this
    /// connection was warned about, one bit each.
    pub removed_messages_warned: Arc<AtomicU8>,
    /// Removed-message warnings held back until the worker's name and SDK
    /// reach the registry: `(index, peer)`.
    pub removed_messages_pending: Arc<std::sync::Mutex<Vec<(usize, std::net::SocketAddr)>>>,
    /// The observe depth of each in-flight invocation forwarded to this
    /// connection at depth > 0: the loop guard's stand-in for the depth of
    /// what the connection does meanwhile without saying (calls from a worker
    /// without `observe.v1`, registrations, telemetry; see
    /// [`WorkerConnection::inflight_depth`]).
    pub inflight_depths: Arc<std::sync::Mutex<InflightDepths>>,
    /// The routed calls this connection answered last, when it declared
    /// `observe.v2`: its report items for them are refused (decision 38).
    pub routed_answers: Arc<crate::observer::RoutedAnswers>,
    /// A `Reattach`'s `(previous connection, token)` whose observers wait for
    /// this connection's namespace resolution, which runs after its worker
    /// name is granted.
    pub pending_reattach: Arc<std::sync::Mutex<Option<PendingReattach>>>,
    /// The worker-name lease a `Reattach` moved to this connection, until its
    /// register keeps or releases it.
    pub(crate) moved_lease: Arc<std::sync::Mutex<Option<(String, String)>>>,
    /// When the peer last sent bytes (the connection's inbound reader keeps it).
    pub(crate) activity: Arc<crate::workers::worker::inbound::Activity>,
}

crate::thread_safe::thread_safe!(WorkerConnection {
    registered,
    id,
    channel,
    function_ids,
    external_function_ids,
    invocations,
    pending_requests,
    executions,
    given_up,
    runtime,
    version,
    connected_at,
    name,
    description,
    os,
    status,
    telemetry,
    pid,
    isolation,
    fx,
    fx_scope,
    namespace,
    handshake_namespace,
    receive_message_limit,
    receive_limit_requires_upgrade,
    receive_sdk_version,
    session,
    evict,
    writer,
    has_reader,
    cleanup_claimed,
    cleanup_done,
    reattach_token,
    features,
    fx_bindings,
    fx_seal,
    fx_check_client,
    replaced,
    took_over,
    refused_functions,
    removed_messages_warned,
    removed_messages_pending,
    inflight_depths,
    routed_answers,
    pending_reattach,
    moved_lease,
    activity,
    calls_queueing,
});

/// `(previous connection, reattach token)` of a deferred `Reattach`.
pub type PendingReattach = (Uuid, Option<String>);

#[derive(Default)]
pub(crate) struct WorkerFxScope {
    pub current: arc_swap::ArcSwapOption<iii_fx_policy::ScopeLimit>,
    /// Owned by the socket's admission future until this limit is published.
    pub installed: Arc<Notify>,
}

impl WorkerConnection {
    /// Ends the session at once: aborts the writer, which fails the read
    /// loop's pending sends to it, and evicts the connection, so the read loop
    /// exits and runs the cleanup. A loop waiting on another connection's
    /// queue gets there once that one moves or is dropped by its own deadline.
    /// A loop waiting on something else that never returns (an RBAC
    /// registration hook with no answer) is never cleaned up: its name stays
    /// held.
    pub(crate) fn end_session(&self) {
        if let Some(writer) = self.writer.get() {
            writer.abort();
        }
        self.evict.notify_one();
    }

    pub fn new(channel: mpsc::Sender<Outbound>) -> Self {
        let id = Uuid::new_v4();
        Self {
            id,
            channel,
            invocations: Arc::default(),
            registered: Arc::default(),
            pending_requests: Arc::default(),
            executions: Arc::default(),
            given_up: Arc::default(),
            function_ids: Arc::new(RwLock::new(HashSet::new())),
            external_function_ids: Arc::new(RwLock::new(HashSet::new())),
            runtime: None,
            version: None,
            connected_at: Timestamp::now(),
            name: None,
            description: None,
            os: None,
            status: WorkerConnectionStatus::Connected,
            telemetry: None,
            pid: None,
            isolation: None,
            fx: None,
            fx_scope: Arc::default(),
            namespace: None,
            handshake_namespace: None,
            receive_message_limit: Arc::new(AtomicUsize::new(
                crate::workers::worker::MAX_JSON_FRAME_BYTES,
            )),
            receive_limit_requires_upgrade: Arc::new(AtomicBool::new(true)),
            receive_sdk_version: Arc::new(StdRwLock::new(None)),
            session: None,
            evict: Arc::new(Notify::new()),
            writer: Arc::default(),
            has_reader: Arc::new(AtomicBool::new(false)),
            cleanup_claimed: Arc::new(AtomicBool::new(false)),
            calls_queueing: Arc::default(),
            cleanup_done: Arc::new(watch::channel(false).0),
            reattach_token: Uuid::new_v4(),
            features: Arc::new(WorkerFeatures::default()),
            fx_bindings: Default::default(),
            fx_seal: None,
            fx_check_client: false,
            replaced: Arc::default(),
            took_over: Arc::default(),
            refused_functions: Arc::default(),
            removed_messages_warned: Arc::new(AtomicU8::new(0)),
            removed_messages_pending: Arc::default(),
            inflight_depths: Arc::default(),
            routed_answers: Arc::new(crate::observer::RoutedAnswers::default()),
            pending_reattach: Arc::default(),
            moved_lease: Arc::default(),
            activity: Arc::new(crate::workers::worker::inbound::Activity::new()),
        }
    }

    pub fn with_session(channel: mpsc::Sender<Outbound>, session: Session) -> Self {
        let id = Uuid::new_v4();
        Self {
            id,
            channel,
            invocations: Arc::default(),
            registered: Arc::default(),
            pending_requests: Arc::default(),
            executions: Arc::default(),
            given_up: Arc::default(),
            function_ids: Arc::new(RwLock::new(HashSet::new())),
            external_function_ids: Arc::new(RwLock::new(HashSet::new())),
            runtime: None,
            version: None,
            connected_at: Timestamp::now(),
            name: None,
            description: None,
            os: None,
            status: WorkerConnectionStatus::Connected,
            telemetry: None,
            pid: None,
            isolation: None,
            fx: None,
            fx_scope: Arc::default(),
            namespace: None,
            handshake_namespace: None,
            session: Some(Arc::new(session)),
            evict: Arc::new(Notify::new()),
            writer: Arc::default(),
            has_reader: Arc::new(AtomicBool::new(false)),
            cleanup_claimed: Arc::new(AtomicBool::new(false)),
            calls_queueing: Arc::default(),
            cleanup_done: Arc::new(watch::channel(false).0),
            receive_message_limit: Arc::new(AtomicUsize::new(
                crate::workers::worker::MAX_JSON_FRAME_BYTES,
            )),
            receive_limit_requires_upgrade: Arc::new(AtomicBool::new(true)),
            receive_sdk_version: Arc::new(StdRwLock::new(None)),
            reattach_token: Uuid::new_v4(),
            features: Arc::new(WorkerFeatures::default()),
            fx_bindings: Default::default(),
            fx_seal: None,
            fx_check_client: false,
            replaced: Arc::default(),
            took_over: Arc::default(),
            refused_functions: Arc::default(),
            removed_messages_warned: Arc::new(AtomicU8::new(0)),
            removed_messages_pending: Arc::default(),
            inflight_depths: Arc::default(),
            routed_answers: Arc::new(crate::observer::RoutedAnswers::default()),
            pending_reattach: Arc::default(),
            moved_lease: Arc::default(),
            activity: Arc::new(crate::workers::worker::inbound::Activity::new()),
        }
    }

    /// Notes that the engine refused this worker `function`, which the worker in `served_by`
    /// serves, or with `None` that it no longer does.
    pub(crate) fn note_refused(&self, function: &str, served_by: Option<Option<String>>) {
        let mut refused = self
            .refused_functions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        refused.retain(|(name, _)| name != function);
        if let Some(owner) = served_by {
            refused.push((function.to_string(), owner));
        }
    }

    pub async fn function_count(&self) -> usize {
        let regular = self.function_ids.read().await.len();
        let external = self.external_function_ids.read().await.len();
        regular + external
    }

    pub async fn invocation_count(&self) -> usize {
        self.invocations.lock().len()
    }

    pub async fn get_function_ids(&self) -> Vec<String> {
        let mut function_ids = self.function_ids.read().await.clone();
        function_ids.extend(self.external_function_ids.read().await.iter().cloned());
        function_ids.into_iter().collect()
    }

    pub async fn get_regular_function_ids(&self) -> Vec<String> {
        self.function_ids.read().await.iter().cloned().collect()
    }

    pub async fn include_function_id(&self, function_id: &str) {
        self.function_ids
            .write()
            .await
            .insert(function_id.to_owned());
    }

    pub async fn include_external_function_id(&self, function_id: &str) {
        self.external_function_ids
            .write()
            .await
            .insert(function_id.to_owned());
    }

    pub async fn has_external_function_id(&self, function_id: &str) -> bool {
        self.external_function_ids
            .read()
            .await
            .contains(function_id)
    }

    pub async fn get_external_function_ids(&self) -> Vec<String> {
        self.external_function_ids
            .read()
            .await
            .iter()
            .cloned()
            .collect()
    }

    pub async fn add_invocation(&self, invocation_id: Uuid) {
        let mut pending = self.invocations.lock();
        pending.insert(invocation_id, None);
        self.executions
            .lock()
            .insert(invocation_id, Execution::default());
    }

    /// Forgets `invocation_id`; `true` when it was this connection's.
    pub async fn remove_invocation(&self, invocation_id: &Uuid) -> bool {
        let mut ids = self.invocations.lock();
        let removed = self
            .forget_execution(&mut self.executions.lock(), invocation_id)
            .is_some();
        ids.remove(invocation_id);
        self.forget_inflight_depth(invocation_id);
        removed
    }

    pub(crate) fn registered(&self) -> std::sync::MutexGuard<'_, Registered> {
        self.registered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn lock_pending_requests(&self) -> std::sync::MutexGuard<'_, PendingRequests> {
        self.pending_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn forget_generation(&self, id: &Uuid, generation: u64) {
        let mut ids = self.invocations.lock();
        if ids.get(id) == Some(&Some(generation)) {
            ids.remove(id);
        }
    }

    /// Takes a delivery out of `executions`: its handler ended.
    pub(crate) fn forget_execution(
        &self,
        executions: &mut HashMap<Uuid, Execution>,
        id: &Uuid,
    ) -> Option<Execution> {
        let execution = executions.remove(id)?;
        if execution.abandoned {
            self.lock_given_up().retain(|known| known != id);
        }
        Some(execution)
    }

    /// Takes out a delivery whose frame was not sent: its handler never ran.
    pub(crate) fn unsent_execution(&self, id: &Uuid) -> Option<Execution> {
        let mut executions = self.executions.lock();
        let execution = self.forget_execution(&mut executions, id)?;
        if let Some((above, generation)) = execution.above
            && let Some(above) = executions.get_mut(&above)
            && above.generation == generation
        {
            above.limited_below = above.limited_below.saturating_sub(1);
        }
        Some(execution)
    }

    fn lock_given_up(&self) -> std::sync::MutexGuard<'_, VecDeque<Uuid>> {
        self.given_up.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The engine stops waiting for this delivery. It stays known until its handler answers or
    /// the connection ends, because the handler can still make calls: the last
    /// [`MAX_GIVEN_UP`] of them.
    pub(crate) fn abandon_execution(&self, id: &Uuid, generation: u64) {
        let _ids = self.invocations.lock();
        let mut executions = self.executions.lock();
        if let Some(execution) = executions.get_mut(id)
            && execution.generation == Some(generation)
            && !std::mem::replace(&mut execution.abandoned, true)
        {
            self.forget_inflight_depth(id);
            let mut given_up = self.lock_given_up();
            given_up.push_back(*id);
            if given_up.len() > MAX_GIVEN_UP
                && let Some(oldest) = given_up.pop_front()
            {
                executions.remove(&oldest);
            }
        }
    }

    /// The engine stops waiting for this delivery, and its id stays in use until its handler
    /// answers or the connection ends.
    pub(crate) fn release_depth(&self, id: &Uuid, generation: u64) {
        let executions = self.executions.lock();
        if executions
            .get(id)
            .is_some_and(|execution| execution.generation == Some(generation))
        {
            self.forget_inflight_depth(id);
        }
    }

    /// Whether the delivery that `caller` names went out with FX limits. `None`: this connection
    /// runs no such delivery. The SDK writes `caller`, so only this record gives the answer.
    ///
    /// A function that the worker calls itself, in process, has an id of the SDK: its parent is
    /// the delivery.
    pub(crate) fn runs_with_limits(&self, caller: &crate::protocol::Caller) -> Option<bool> {
        let parse = |id: Option<&str>| Uuid::parse_str(id?).ok();
        let executions = self.executions.lock();
        let running = |id: Option<Uuid>| executions.get(&id?);
        if let Some(execution) = running(parse(caller.invocation_id.as_deref())) {
            return Some(execution.limited);
        }
        let parent = caller.parent.as_ref()?.invocation_id.as_deref();
        running(parse(parent))
            .filter(|e| e.limited || e.limited_below == 0)
            .map(|e| e.limited)
    }

    /// Records that `invocation_id`, forwarded to this connection, runs at
    /// `depth` (> 0).
    pub fn remember_inflight_depth(&self, invocation_id: Uuid, depth: u32) {
        self.inflight_depths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(invocation_id, depth);
    }

    pub fn forget_inflight_depth(&self, invocation_id: &Uuid) {
        self.inflight_depths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(invocation_id);
    }

    /// The loop guard's heuristic for what this connection does without
    /// carrying `observe_depth` (calls from a worker without `observe.v1`,
    /// function registrations, telemetry): it is taken to be at the deepest
    /// depth among the invocations it is running. A false positive is
    /// possible only when the worker handles a deep activation and,
    /// meanwhile, does something unrelated. An invocation's depth stays
    /// until the worker answers it, the connection closes, or an activation
    /// timeout abandons it; a caller that gives up any other way does not
    /// clear it, so a hung handler pins its depth until then.
    pub fn inflight_depth(&self) -> Option<u32> {
        self.inflight_depths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deepest()
    }

    /// Whether this is the first frame of the removed message type `index`
    /// this connection sent: true once per connection and type.
    pub fn first_removed_message(&self, index: usize) -> bool {
        let bit = 1u8 << index;
        self.removed_messages_warned
            .fetch_or(bit, Ordering::Relaxed)
            & bit
            == 0
    }
}

/// The depths of the invocations a connection runs at a depth above 0 (see
/// [`WorkerConnection::inflight_depth`]), and how many run at each depth: the
/// deepest is read on every frame the connection sends without a depth, in
/// `O(log d)` for `d` distinct depths, however many invocations are in
/// flight.
#[derive(Debug, Default)]
pub struct InflightDepths {
    by_invocation: HashMap<Uuid, u32>,
    by_depth: std::collections::BTreeMap<u32, usize>,
}

impl InflightDepths {
    fn insert(&mut self, invocation_id: Uuid, depth: u32) {
        if let Some(previous) = self.by_invocation.insert(invocation_id, depth) {
            self.uncount(previous);
        }
        *self.by_depth.entry(depth).or_default() += 1;
    }

    fn remove(&mut self, invocation_id: &Uuid) {
        if self.by_invocation.is_empty() {
            return;
        }
        if let Some(depth) = self.by_invocation.remove(invocation_id) {
            self.uncount(depth);
        }
    }

    fn deepest(&self) -> Option<u32> {
        self.by_depth.last_key_value().map(|(depth, _)| *depth)
    }

    fn uncount(&mut self, depth: u32) {
        if let std::collections::btree_map::Entry::Occupied(mut entry) = self.by_depth.entry(depth)
        {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn make_worker() -> WorkerConnection {
        let (tx, _rx) = mpsc::channel(8);
        WorkerConnection::new(tx)
    }

    #[test]
    fn worker_pid_defaults_to_none() {
        let worker = make_worker();
        assert!(worker.pid.is_none());
    }

    #[test]
    fn worker_features_are_fixed_by_the_first_declaration_that_lists_any() {
        let worker = make_worker();
        assert!(!worker.features.observe_v1());
        assert!(!worker.features.local_dispatch_v1());

        assert!(
            !worker.features.set(&[]),
            "an empty declaration fixes nothing"
        );
        assert!(worker.features.set(&["observe.v1".to_string()]));
        assert!(worker.features.observe_v1());
        assert!(!worker.features.local_dispatch_v1());

        assert!(
            !worker.features.set(&["local-dispatch.v1".to_string()]),
            "a later declaration is ignored"
        );
        assert!(worker.features.observe_v1());
        assert!(!worker.features.local_dispatch_v1());
        assert_eq!(worker.features.declared(), vec!["observe.v1"]);
    }

    #[test]
    fn observe_v2_includes_observe_v1() {
        let worker = make_worker();
        assert!(!worker.features.observe_v2());
        assert!(worker.features.set(&["observe.v2".to_string()]));
        assert!(worker.features.observe_v1() && worker.features.observe_v2());

        let v1 = make_worker();
        assert!(v1.features.set(&["observe.v1".to_string()]));
        assert!(v1.features.observe_v1() && !v1.features.observe_v2());
    }

    #[test]
    fn observe_capture_is_its_own_feature() {
        let worker = make_worker();
        assert!(!worker.features.observe_capture());
        assert!(
            worker
                .features
                .set(&["observe.v2".to_string(), "observe.capture".to_string()])
        );
        assert!(worker.features.observe_v2() && worker.features.observe_capture());

        let rc = make_worker();
        assert!(rc.features.set(&["observe.v2".to_string()]));
        assert!(rc.features.observe_v2() && !rc.features.observe_capture());

        let capture_only = make_worker();
        assert!(capture_only.features.set(&["observe.capture".to_string()]));
        assert!(capture_only.features.observe_capture() && !capture_only.features.observe_v2());
    }

    #[test]
    fn fx_publication_v1_is_independent_of_other_fx_features() {
        use crate::protocol::{
            FEATURE_FX_CONTEXT_V1, FEATURE_FX_FUNCTION_POLICY_V1, FEATURE_FX_PUBLICATION_V1,
        };

        let features = WorkerFeatures::default();
        assert!(!features.fx_publication_v1());
        assert!(features.set(&[
            FEATURE_FX_CONTEXT_V1.into(),
            FEATURE_FX_FUNCTION_POLICY_V1.into()
        ]));
        assert!(!features.fx_publication_v1());
        assert!(!features.set(&[FEATURE_FX_PUBLICATION_V1.into()]));
        assert!(!features.fx_publication_v1());

        let publication_only = WorkerFeatures::default();
        assert!(publication_only.set(&[FEATURE_FX_PUBLICATION_V1.into()]));
        assert!(publication_only.fx_publication_v1());
        assert!(!publication_only.fx_context_v1());
    }

    #[test]
    fn worker_features_are_bounded() {
        let worker = make_worker();
        let mut features: Vec<String> = (0..40).map(|i| format!("feature.{i}")).collect();
        features.insert(0, "x".repeat(WorkerFeatures::MAX_FEATURE_LEN + 1));
        features.push("observe.v1".to_string());
        assert!(worker.features.set(&features));
        let kept = worker.features.declared();
        assert_eq!(kept.len(), WorkerFeatures::MAX_FEATURES);
        assert!(
            kept.iter()
                .all(|f| f.len() <= WorkerFeatures::MAX_FEATURE_LEN)
        );
        assert_eq!(
            kept[0], "feature.0",
            "an over-long name is dropped, not truncated"
        );
        assert!(
            !worker.features.observe_v1(),
            "only what was kept counts: observe.v1 came after the first 32"
        );
    }

    #[test]
    fn set_worker_features_reaches_every_clone() {
        crate::workers::observability::metrics::ensure_default_meter();
        let registry = WorkerConnectionRegistry::new();
        let worker = make_worker();
        let snapshot = worker.clone();
        registry.register_worker(worker);

        registry.set_worker_features(
            &snapshot.id,
            &["observe.v1".to_string(), "observe.v2".to_string()],
        );

        assert!(snapshot.features.observe_v1());
        assert!(snapshot.features.observe_v2());
    }

    #[test]
    fn worker_telemetry_meta_debug_includes_all_fields() {
        let telemetry = WorkerConnectionTelemetryMeta {
            language: Some("rust".to_string()),
            project_name: Some("iii".to_string()),
            framework: Some("axum".to_string()),
        };

        let debug = format!("{telemetry:?}");
        assert!(debug.contains("rust"));
        assert!(debug.contains("iii"));
        assert!(debug.contains("axum"));
    }

    #[test]
    fn worker_status_as_str_and_from_str_cover_all_variants() {
        assert_eq!(WorkerConnectionStatus::Connected.as_str(), "connected");
        assert_eq!(WorkerConnectionStatus::Available.as_str(), "available");
        assert_eq!(WorkerConnectionStatus::Busy.as_str(), "busy");
        assert_eq!(
            WorkerConnectionStatus::Disconnected.as_str(),
            "disconnected"
        );

        assert_eq!(
            WorkerConnectionStatus::from_str("available").unwrap(),
            WorkerConnectionStatus::Available
        );
        assert_eq!(
            WorkerConnectionStatus::from_str("BUSY").unwrap(),
            WorkerConnectionStatus::Busy
        );
        assert_eq!(
            WorkerConnectionStatus::from_str("disconnected").unwrap(),
            WorkerConnectionStatus::Disconnected
        );
        assert_eq!(
            WorkerConnectionStatus::from_str("unknown").unwrap(),
            WorkerConnectionStatus::Connected
        );
    }

    #[test]
    fn activation_cleanup_preserves_other_generations_and_their_depth() {
        let (tx, _rx) = mpsc::channel(8);
        let worker = WorkerConnection::new(tx);
        let id = Uuid::new_v4();
        worker.invocations.lock().insert(id, Some(3));
        let running = Execution {
            generation: Some(2),
            ..Execution::default()
        };
        worker.executions.lock().insert(id, running);
        worker.remember_inflight_depth(id, 4);

        worker.abandon_execution(&id, 1);
        assert_eq!(worker.executions.lock().get(&id), Some(&running));
        assert_eq!(worker.inflight_depth(), Some(4));
        worker.abandon_execution(&id, 2);
        assert!(worker.executions.lock().get(&id).unwrap().abandoned);
        assert_eq!(worker.inflight_depth(), None);
        assert_eq!(worker.invocations.lock().get(&id), Some(&Some(3)));
    }

    #[tokio::test]
    async fn worker_with_session_tracks_functions_external_ids_and_invocations() {
        use crate::engine::Engine;
        use crate::workers::worker::WorkerManagerConfig;

        let (tx, _rx) = mpsc::channel(8);
        let session = Session {
            engine: Arc::new(Engine::new()),
            config: Arc::new(WorkerManagerConfig::default()),
            ip_address: "127.0.0.1".to_string(),
            session_id: Uuid::new_v4(),
            namespaces: Default::default(),
            allowed_functions: vec![],
            forbidden_functions: vec![],
            allow_function_registration: false,
            context: serde_json::json!({}),
            function_registration_prefix: None,
            fx_seal: None,
            standing: Default::default(),
        };
        let worker = WorkerConnection::with_session(tx, session);
        assert_eq!(
            worker.session.as_ref().unwrap().ip_address.as_str(),
            "127.0.0.1"
        );

        worker.include_function_id("fn.local").await;
        worker.include_external_function_id("fn.remote").await;
        assert!(worker.has_external_function_id("fn.remote").await);
        assert_eq!(worker.function_count().await, 2);

        let mut function_ids = worker.get_function_ids().await;
        function_ids.sort();
        assert_eq!(
            function_ids,
            vec!["fn.local".to_string(), "fn.remote".to_string()]
        );
        assert_eq!(
            worker.get_regular_function_ids().await,
            vec!["fn.local".to_string()]
        );
        assert_eq!(
            worker.get_external_function_ids().await,
            vec!["fn.remote".to_string()]
        );

        let invocation_id = Uuid::new_v4();
        worker.add_invocation(invocation_id).await;
        assert_eq!(worker.invocation_count().await, 1);
        worker.remove_invocation(&invocation_id).await;
        assert_eq!(worker.invocation_count().await, 0);
    }

    #[test]
    fn unregister_worker_does_not_panic_with_unknown_id() {
        crate::workers::observability::metrics::ensure_default_meter();
        let registry = WorkerConnectionRegistry::new();
        registry.unregister_worker(&Uuid::new_v4());
    }

    #[tokio::test]
    async fn worker_registry_registers_updates_and_unregisters_workers() {
        crate::workers::observability::metrics::ensure_default_meter();

        let registry = WorkerConnectionRegistry::new();
        let worker = make_worker();
        let worker_id = worker.id;
        registry.register_worker(worker);

        let telemetry = WorkerConnectionTelemetryMeta {
            language: Some("rust".to_string()),
            project_name: Some("iii".to_string()),
            framework: Some("tokio".to_string()),
        };

        registry.update_worker_metadata(
            &worker_id,
            "node".to_string(),
            Some("1.0.0".to_string()),
            Some("worker-a".to_string()),
            None,
            Some("linux".to_string()),
            Some(telemetry.clone()),
            None,
            None,
            None,
        );
        registry.update_worker_status(&worker_id, WorkerConnectionStatus::Busy);
        registry.update_worker_status(&Uuid::new_v4(), WorkerConnectionStatus::Available);

        let stored = registry.get_worker(&worker_id).expect("registered worker");
        assert_eq!(stored.runtime.as_deref(), Some("node"));
        assert_eq!(stored.version.as_deref(), Some("1.0.0"));
        assert_eq!(stored.name.as_deref(), Some("worker-a"));
        assert_eq!(stored.os.as_deref(), Some("linux"));
        assert_eq!(stored.status, WorkerConnectionStatus::Busy);
        assert!(stored.pid.is_none());
        assert!(stored.isolation.is_none());
        assert_eq!(
            serde_json::to_value(stored.telemetry).expect("serialize telemetry"),
            json!(telemetry)
        );

        assert_eq!(registry.list_workers().len(), 1);
        registry.unregister_worker(&worker_id);
        assert!(registry.get_worker(&worker_id).is_none());
        assert!(registry.list_workers().is_empty());
    }

    #[test]
    fn update_worker_metadata_stores_pid_and_isolation() {
        crate::workers::observability::metrics::ensure_default_meter();
        let registry = WorkerConnectionRegistry::new();
        let worker = make_worker();
        let worker_id = worker.id;
        registry.register_worker(worker);

        registry.update_worker_metadata(
            &worker_id,
            "node".to_string(),
            Some("18.0.0".to_string()),
            None,
            None,
            None,
            None,
            Some(1234u32),
            Some("libkrun".to_string()),
            None,
        );

        let stored = registry.get_worker(&worker_id).expect("worker exists");
        assert_eq!(stored.pid, Some(1234u32));
        assert_eq!(stored.isolation.as_deref(), Some("libkrun"));
    }

    #[test]
    fn get_namespace_falls_back_to_default() {
        crate::workers::observability::metrics::ensure_default_meter();
        let registry = WorkerConnectionRegistry::new();
        let worker = make_worker();
        let worker_id = worker.id;
        assert!(worker.namespace.is_none());
        registry.register_worker(worker);

        assert_eq!(registry.get_namespace(&worker_id), DEFAULT_NAMESPACE);
    }

    #[test]
    fn get_namespace_returns_connection_namespace() {
        crate::workers::observability::metrics::ensure_default_meter();
        let registry = WorkerConnectionRegistry::new();
        let worker = make_worker();
        let worker_id = worker.id;
        registry.register_worker(worker);

        registry.update_worker_metadata(
            &worker_id,
            "node".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("orders".to_string()),
        );

        assert_eq!(registry.get_namespace(&worker_id), "orders");
    }

    #[test]
    fn worker_connection_constructors_default_isolation_to_none() {
        let (tx, _rx) = mpsc::channel::<Outbound>(1);
        let worker = WorkerConnection::new(tx);
        assert!(worker.isolation.is_none());
    }

    /// The deepest in-flight depth follows the invocations in flight,
    /// including one remembered again at another depth.
    #[test]
    fn the_deepest_inflight_depth_follows_what_is_in_flight() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let worker = WorkerConnection::new(tx);
        assert_eq!(worker.inflight_depth(), None);
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        worker.remember_inflight_depth(a, 2);
        worker.remember_inflight_depth(b, 5);
        worker.remember_inflight_depth(c, 5);
        assert_eq!(worker.inflight_depth(), Some(5));
        worker.forget_inflight_depth(&b);
        assert_eq!(worker.inflight_depth(), Some(5));
        worker.forget_inflight_depth(&c);
        assert_eq!(worker.inflight_depth(), Some(2));
        worker.remember_inflight_depth(a, 3);
        assert_eq!(worker.inflight_depth(), Some(3));
        worker.forget_inflight_depth(&a);
        worker.forget_inflight_depth(&a);
        assert_eq!(worker.inflight_depth(), None);
    }
}
