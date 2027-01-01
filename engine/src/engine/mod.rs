// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

mod forward;
mod fx_audit;
mod fx_call;
mod fx_changed;
mod fx_check;
pub(crate) mod fx_graph;
mod fx_needs;
pub mod handover;
mod pause;
#[cfg(test)]
mod publication_registration_tests;
pub(crate) use fx_audit::{FxAuditInput, FxAuditOutput, Noted};
pub(crate) use fx_call::{FX_CALL, FxCallInput, invalid as invalid_fx_call};
pub(crate) use fx_changed::FxChangedEvent;
pub(crate) use fx_check::{FX_CHECK, FxCheckInput, FxCheckOutput};
pub(crate) use fx_needs::{FxNeedsInput, FxNeedsOutput};
use std::{
    borrow::Cow, collections::VecDeque, net::SocketAddr, ops::ControlFlow, sync::Arc,
    time::Duration,
};

use axum::{
    extract::ws::WebSocket,
    http::{HeaderMap, Uri},
};
use dashmap::DashMap;
use futures_util::{FutureExt, SinkExt, StreamExt};
use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, oneshot::error::RecvError};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use uuid::Uuid;

pub use crate::workers::calls_record::Cause;
use crate::{
    function::{Function, FunctionHandler, FunctionResult, FunctionsRegistry},
    fx::route::RouteCheck,
    invocation::{InvocationHandler, http_function::HttpFunctionConfig},
    protocol::{
        DEFAULT_NAMESPACE, ErrorBody, FUNCTION_NAMESPACE_CONFLICT, Message, NAMESPACE_FORBIDDEN,
        WORKER_NAMESPACE_CONFLICT, effective_namespace,
    },
    services::{Service, ServicesRegistry},
    telemetry::{
        ingest_otlp_json, ingest_otlp_logs, ingest_otlp_metrics, inject_baggage_from_context,
        inject_traceparent_from_context,
    },
    worker_connections::{RuntimeWorkerInfo, WorkerConnection, WorkerConnectionRegistry},
    workers::worker::rbac_session::Session,
    workers::{
        calls_record::{self, SentMessage, Why},
        http_functions::HttpFunctionsWorker,
        worker::{
            WorkerManagerConfig,
            channels::ChannelManager,
            inbound::{Inbound, Oversized},
            rbac_session,
            worker_socket::WorkerSocket,
        },
    },
};

/// Magic prefix for OTLP binary frames (used by SDKs for trace spans)
const OTLP_WS_PREFIX: &[u8] = b"OTLP";
/// Magic prefix for metrics binary frames (used by SDKs for OTEL metrics)
const MTRC_WS_PREFIX: &[u8] = b"MTRC";
/// Magic prefix for logs binary frames (used by SDKs for OTEL logs)
const LOGS_WS_PREFIX: &[u8] = b"LOGS";

/// How long a `Reattach` waits for the evicted previous connection's read
/// loop to exit and finish its own cleanup before tearing the connection
/// down directly (wedged reader guard).
const REATTACH_EVICT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Total time allowed to enqueue and flush a fatal worker-name rejection.
const REGISTRATION_REJECTION_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// Maximum queued registration bytes for a connection whose admission is not
/// bounded by the legacy grace timer (explicit namespace, name wait, or a
/// session that may not use `default`).
const MAX_WAITING_REGISTRATION_BYTES: usize = crate::workers::worker::MAX_JSON_MESSAGE_BYTES;

/// Maximum number of the registrations [`MAX_WAITING_REGISTRATION_BYTES`]
/// limits: a queued message takes memory beyond its encoded bytes.
const MAX_WAITING_REGISTRATIONS: usize = 4096;

/// Maximum number of the registrations that arrive while the queued ones are
/// replayed. A worker sends its registrations right after its announcement, so
/// a large one can have more than [`MAX_WAITING_REGISTRATIONS`] here.
const MAX_DRAINING_REGISTRATIONS: usize = 65_536;

/// Bound the staging overhead even when a peer sends empty or tiny frames.
const MAX_FX_ADMISSION_FRAMES: usize = 4096;

type FxAdmission = futures_util::future::BoxFuture<'static, anyhow::Result<()>>;

/// A call that the session of its caller does not open: the call itself, or the one of the job
/// that it queues.
pub(crate) struct RefusedCall<'a> {
    pub namespace: Option<&'a str>,
    pub function_id: &'a str,
    pub data: &'a Value,
    pub error: ErrorBody,
}

/// Function provided by the standalone `queue` worker in each project
/// namespace. The engine owns receipt generation and uses this function only
/// as the durable transport boundary.
pub(crate) const ENQUEUE_PROVIDER_FUNCTION_ID: &str = "engine::queue::enqueue";

/// Engine-shaped functions that the standalone queue worker provides inside
/// each project namespace. These IDs are safe exceptions to the reserved
/// `engine::*` rule because queue dispatch resolves them in an explicit target
/// namespace; all other `engine::*` registrations remain restricted to
/// `default`.
const NAMESPACE_SCOPED_QUEUE_FUNCTION_IDS: &[&str] = &[
    ENQUEUE_PROVIDER_FUNCTION_ID,
    "engine::queue::list_topics",
    "engine::queue::topic_stats",
    "engine::queue::dlq_topics",
    "engine::queue::dlq_messages",
];

/// Prefixes owned by an in-process engine worker. A WS worker may not register
/// them in `default`; other namespaces stay open.
const ENGINE_RESERVED_PREFIXES: &[&str] = &[iii_sandbox_contract::PUBLIC_PREFIX];

/// The `owner_worker_id` of a refusal of an id a worker listener calls itself
/// (see [`Engine::add_listener`]): as with the reserved prefixes, no worker
/// owns it.
const RESERVED_FOR_LISTENER: &str = "engine (called by a worker listener)";

/// Returns whether a function is an official namespace-scoped queue provider.
pub(crate) fn is_namespace_scoped_queue_function(function_id: &str) -> bool {
    NAMESPACE_SCOPED_QUEUE_FUNCTION_IDS.contains(&function_id)
}

/// How long a freshly connected worker's registrations wait for the namespace
/// to arrive before the engine gives up and files them under
/// [`DEFAULT_NAMESPACE`].
///
/// Only legacy sockets without a namespace in their upgrade use this fallback.
/// A declared socket waits for its authorized `engine::workers::register`,
/// including while `Reattach` waits for the previous socket to be cleaned up,
/// and so does one whose auth function does not allow it the default namespace.
pub const REGISTRATION_NAMESPACE_GRACE: Duration = Duration::from_secs(5);

/// Per-connection namespace resolution state.
///
/// `Draining` is not just bookkeeping: the drain runs on the task handling
/// `engine::workers::register` (or on the grace timer), concurrently with the
/// connection's WS read loop. Flipping straight to `Resolved` before the queue
/// empties would let a message arriving mid-drain register immediately and
/// overtake the ones still queued ahead of it. Keeping the connection in
/// `Draining` routes those arrivals to the back of the same queue, so the
/// drainer applies everything in arrival order and only publishes `Resolved`
/// once the queue is empty.
enum NamespaceState {
    /// Namespace unknown; registration messages queue in arrival order. The
    /// count is their encoded bytes when subject to [`MAX_WAITING_REGISTRATION_BYTES`].
    Pending(VecDeque<Message>, usize),
    /// Namespace known, queue not yet empty. What arrives now waits behind it.
    Draining(String, VecDeque<Message>, Arrivals),
    /// Namespace known and queue drained; registrations take the direct path.
    Resolved(String),
    /// The connection is being torn down. Carries the namespace so
    /// `cleanup_worker` still releases registrations from where the drain put
    /// them. A drain observing this stops rather than registering functions
    /// for a worker that is already gone.
    Aborted(String),
}

/// The registrations that arrived during a drain and wait for it, each with its
/// encoded bytes. What was queued before the drain is not counted here: it had
/// its own limit.
#[derive(Default)]
struct Arrivals {
    queue: VecDeque<(Message, usize)>,
    bytes: usize,
}

/// How long `value` is as JSON.
pub(crate) fn json_size(value: &impl serde::Serialize) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, part: &[u8]) -> std::io::Result<usize> {
            self.0 += part.len();
            Ok(part.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

impl Arrivals {
    /// `false`: past [`MAX_WAITING_REGISTRATION_BYTES`] or
    /// [`MAX_DRAINING_REGISTRATIONS`], and `msg` is not queued.
    fn push(&mut self, msg: &Message) -> bool {
        let bytes = serde_json::to_vec(msg).map_or(0, |encoded| encoded.len());
        if self.bytes + bytes > MAX_WAITING_REGISTRATION_BYTES
            || self.queue.len() >= MAX_DRAINING_REGISTRATIONS
        {
            return false;
        }
        self.bytes += bytes;
        self.queue.push_back((msg.clone(), bytes));
        true
    }

    fn pop(&mut self) -> Option<Message> {
        let (msg, bytes) = self.queue.pop_front()?;
        self.bytes -= bytes;
        Some(msg)
    }
}

/// The refusal every blank-namespace guard sends back, naming the field so the
/// caller knows which namespace field was the empty one.
fn blank_namespace_message(field: &str) -> String {
    format!(
        "`{field}` is empty: it was named and left blank. Give it a name, or omit it to use \
         `{}`.",
        DEFAULT_NAMESPACE
    )
}

/// Registration messages are the only ones whose effect depends on the
/// connection's namespace, so they are the only ones worth buffering.
///
/// `UnregisterFunction` is included even though it is not itself a
/// registration: leaving it unbuffered would let it run against an empty
/// registry while the matching `RegisterFunction` still sits in the queue,
/// inverting the pair and resurrecting a function the worker retired.
///
/// `Observe` / `Unobserve` are buffered to preserve arrival order relative to
/// the same connection's `RegisterFunction`s: an observer's target is often a
/// function the same connection registered just before, and draining in order
/// means it is already in the registry by the time the observer's RBAC gate
/// inspects it.
fn is_namespaced_registration(msg: &Message) -> bool {
    matches!(
        msg,
        Message::RegisterFunction { .. }
            | Message::RegisterService { .. }
            | Message::UnregisterFunction { .. }
            | Message::Observe { .. }
            | Message::Unobserve { .. }
    )
}

/// Whether `worker` connected through a listener with `worker_name_conflict:
/// wait`, where a held worker name is waited for instead of refused.
fn waits_for_its_name(worker: &WorkerConnection) -> bool {
    worker.session.as_ref().is_some_and(|session| {
        session.config.worker_name_conflict == crate::workers::worker::WorkerNameConflict::Wait
    })
}

/// Whether `worker`'s auth function scoped it to namespaces without `default`:
/// it may register nothing there, so its registrations have no namespace to
/// fall back to and wait for its `engine::workers::register`.
fn may_not_use_default(worker: &WorkerConnection) -> bool {
    worker
        .session
        .as_ref()
        .is_some_and(|session| !session.may_declare(DEFAULT_NAMESPACE))
}

/// The 0.25 message types this engine does not decode, with what replaces
/// each. A worker that sends one gets one `warn` per connection and type
/// (`WorkerConnection::first_removed_message`), and the frame is dropped.
pub(crate) const REMOVED_MESSAGES: [(&str, &str); 5] = [
    (
        "registertriggertype",
        "register an observable function instead (`args_format` for its args, `private: true` \
         for an event source)",
    ),
    (
        "unregistertriggertype",
        "unregister the observable function that replaces the type instead",
    ),
    (
        "registertrigger",
        "observe the function that replaces the type with iii.observe(source, target) instead",
    ),
    ("unregistertrigger", "dispose the observer instead"),
    (
        "triggerregistrationresult",
        "acknowledge observers with `observerack` instead",
    ),
];

/// Handles binary frames with OTEL telemetry prefixes.
/// Returns true if the frame was handled (matched a known prefix), false otherwise.
async fn handle_telemetry_frame(bytes: &[u8], peer: &SocketAddr) -> bool {
    // Match on the prefix to determine which handler to use
    let (_prefix, name, result) = if bytes.starts_with(OTLP_WS_PREFIX) {
        let payload = &bytes[OTLP_WS_PREFIX.len()..];
        match std::str::from_utf8(payload) {
            Ok(json_str) => (OTLP_WS_PREFIX, "OTLP", ingest_otlp_json(json_str).await),
            Err(err) => {
                tracing::warn!(peer = %peer, error = ?err, "OTLP payload is not valid UTF-8");
                return true;
            }
        }
    } else if bytes.starts_with(MTRC_WS_PREFIX) {
        let payload = &bytes[MTRC_WS_PREFIX.len()..];
        match std::str::from_utf8(payload) {
            Ok(json_str) => (
                MTRC_WS_PREFIX,
                "Metrics",
                ingest_otlp_metrics(json_str).await,
            ),
            Err(err) => {
                tracing::warn!(peer = %peer, error = ?err, "Metrics payload is not valid UTF-8");
                return true;
            }
        }
    } else if bytes.starts_with(LOGS_WS_PREFIX) {
        let payload = &bytes[LOGS_WS_PREFIX.len()..];
        match std::str::from_utf8(payload) {
            Ok(json_str) => (LOGS_WS_PREFIX, "Logs", ingest_otlp_logs(json_str).await),
            Err(err) => {
                tracing::warn!(peer = %peer, error = ?err, "Logs payload is not valid UTF-8");
                return true;
            }
        }
    } else {
        return false;
    };

    // Log any ingestion errors
    if let Err(err) = result {
        tracing::warn!(peer = %peer, error = ?err, "{} ingestion error", name);
    }
    true
}

/// Messages a connection's writer queues before it flushes them together.
const WRITER_BATCH: usize = 128;

/// Messages a connection's writer can have waiting. A call that finds the
/// queue full waits in a task of its own, so the queue holds a batch: a
/// burst then costs no task per call.
const OUTBOUND_QUEUE: usize = WRITER_BATCH;

/// Each connection's namespace grace timer, with the flag a cancel clears.
type NamespaceGraceTasks = DashMap<
    Uuid,
    (
        tokio::task::JoinHandle<()>,
        Arc<std::sync::atomic::AtomicBool>,
    ),
>;

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Outbound {
    Protocol(Message),
    /// An engine-to-worker `invokefunction` frame, already encoded (see
    /// [`crate::protocol::invoke_frame`]): an observer activation whose
    /// argument shares the event's encoded payloads with its other
    /// activations. The frame stays in pieces while it is queued, and the
    /// writer sends them as they are (see
    /// [`crate::workers::worker::worker_socket::encoded_frames`]), so the
    /// activations queued to a connection hold the payloads once.
    Invoke {
        invocation_id: Option<Uuid>,
        frame: crate::invocation::encoded::EncodedJson,
    },
    /// An `invocationresult` frame, already encoded: the answer to a call the
    /// engine forwarded, around the executor's own text of the result.
    Answer(String),
    Raw(WsMessage),
    /// Write the rejection followed by a Close, flush them, and stop the writer.
    RegistrationRejection {
        message: Message,
        flushed: oneshot::Sender<()>,
    },
}

impl Outbound {
    /// The protocol message it carries, an encoded `invokefunction` frame
    /// decoded; `None` for a raw frame.
    pub fn into_message(self) -> Option<Message> {
        match self {
            Outbound::Protocol(message) | Outbound::RegistrationRejection { message, .. } => {
                Some(message)
            }
            Outbound::Invoke { frame, .. } => serde_json::from_str(&frame.into_text()).ok(),
            Outbound::Answer(frame) => serde_json::from_str(&frame).ok(),
            Outbound::Raw(_) => None,
        }
    }
}

/// A registration refused because a live worker already holds the same worker
/// name or function id in the target namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceConflict {
    pub namespace: String,
    pub name: String,
    pub owner_worker_id: String,
}

#[derive(Debug)]
pub struct RegisterFunctionRequest {
    pub function_id: String,
    pub description: Option<String>,
    pub request_format: Option<Value>,
    pub response_format: Option<Value>,
    pub metadata: Option<Value>,
}

pub type HandlerOutput = FunctionResult<Option<Value>, ErrorBody>;

pub trait HandlerFn<F: Future<Output = HandlerOutput> + Send + 'static>:
    Fn(Value) -> F + Send + Sync + 'static
{
}

impl<H, F> HandlerFn<F> for H
where
    H: Fn(Value) -> F + Send + Sync + 'static,
    F: Future<Output = HandlerOutput> + Send + 'static,
{
}

pub trait SessionHandlerFn<F: Future<Output = HandlerOutput> + Send + 'static>:
    Fn(Value, Option<Arc<Session>>) -> F + Send + Sync + 'static
{
}

impl<H, F> SessionHandlerFn<F> for H
where
    H: Fn(Value, Option<Arc<Session>>) -> F + Send + Sync + 'static,
    F: Future<Output = HandlerOutput> + Send + 'static,
{
}

pub struct Handler<H> {
    pub f: H,
}

impl<H, F> Handler<H>
where
    H: Fn(Value) -> F + Send + Sync + 'static,
    F: Future<Output = HandlerOutput> + Send + 'static,
{
    pub fn new(f: H) -> Self {
        Self { f }
    }

    pub fn call(&self, input: Value) -> F {
        (self.f)(input)
    }
}

pub struct SessionHandler<H> {
    pub f: H,
}

impl<H, F> SessionHandler<H>
where
    H: Fn(Value, Option<Arc<Session>>) -> F + Send + Sync + 'static,
    F: Future<Output = HandlerOutput> + Send + 'static,
{
    pub fn new(f: H) -> Self {
        Self { f }
    }
}

#[allow(async_fn_in_trait)]
pub trait EngineTrait: Send + Sync {
    /// `cause`: see [`Cause`].
    async fn call(
        &self,
        cause: Cause,
        function_id: &str,
        input: impl Serialize + Send,
    ) -> Result<Option<Value>, ErrorBody> {
        self.call_with_metadata(cause, function_id, input, None)
            .await
    }

    /// Engine-orchestration call in the default namespace.
    async fn call_with_metadata(
        &self,
        cause: Cause,
        function_id: &str,
        input: impl Serialize + Send,
        metadata: Option<Value>,
    ) -> Result<Option<Value>, ErrorBody> {
        self.call_with_metadata_ns(cause, DEFAULT_NAMESPACE, function_id, input, metadata)
            .await
    }

    /// Like [`Self::call_with_metadata`] but resolves the target function in an
    /// explicit `namespace`, rather than unconditionally in `default`.
    async fn call_with_metadata_ns(
        &self,
        cause: Cause,
        namespace: &str,
        function_id: &str,
        input: impl Serialize + Send,
        metadata: Option<Value>,
    ) -> Result<Option<Value>, ErrorBody>;

    /// Registers into [`DEFAULT_NAMESPACE`]. Convenience for builtin /
    /// engine-internal workers that are not namespace-aware.
    fn register_function(
        &self,
        request: RegisterFunctionRequest,
        handler: Box<dyn FunctionHandler + Send + Sync>,
    ) {
        self.register_function_ns(DEFAULT_NAMESPACE, request, handler);
    }

    /// Registers into `namespace`. Callers holding a `WorkerConnection` must
    /// use this with the connection's effective namespace, so the registration
    /// lands where the unregister/cleanup paths will look for it.
    fn register_function_ns(
        &self,
        namespace: &str,
        request: RegisterFunctionRequest,
        handler: Box<dyn FunctionHandler + Send + Sync>,
    );
    /// Registers into [`DEFAULT_NAMESPACE`]. Convenience for builtin /
    /// engine-internal workers that are not namespace-aware.
    fn register_function_handler<H, F>(&self, request: RegisterFunctionRequest, handler: Handler<H>)
    where
        H: HandlerFn<F>,
        F: Future<Output = HandlerOutput> + Send + 'static,
    {
        self.register_function_handler_ns(DEFAULT_NAMESPACE, request, handler);
    }
    /// Registers into `namespace`. Callers acting on behalf of a WS connection
    /// (today: `HttpFunctionsWorker`, for HTTP-invocation registrations) must
    /// use this with the connection's effective namespace, so the function lands
    /// where the service registry, the unregister path and `resolve_function`
    /// all agree to look for it.
    fn register_function_handler_ns<H, F>(
        &self,
        namespace: &str,
        request: RegisterFunctionRequest,
        handler: Handler<H>,
    ) where
        H: HandlerFn<F>,
        F: Future<Output = HandlerOutput> + Send + 'static;
    fn register_function_handler_with_session<H, F>(
        &self,
        request: RegisterFunctionRequest,
        handler: SessionHandler<H>,
    ) where
        H: SessionHandlerFn<F>,
        F: Future<Output = HandlerOutput> + Send + 'static;
}

/// How the owner of a `function_owners` entry registered the function: over the
/// regular WebSocket invocation path, or as an HTTP-invocation (external)
/// function. Recorded alongside the owner so a release can assert or branch on
/// it; the two kinds still share one `FunctionsRegistry`, which is why they must
/// share one owner map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvocationKind {
    Regular,
    External,
}

// Keep ordering state only while requests for this key overlap. The callback
// reads function_owners, so publication must not hold an owner-map guard.
#[derive(Default)]
struct PublicationGate {
    next: std::sync::atomic::AtomicU64,
    committed: tokio::sync::Mutex<u64>,
    // Synchronous engine module registration shares only the non-awaiting commit.
    mutation: std::sync::Mutex<()>,
    /// Tests: callers of [`Self::lock_mutation`] that found `mutation` held.
    #[cfg(test)]
    waiters: std::sync::atomic::AtomicUsize,
}

impl PublicationGate {
    fn lock_mutation(&self) -> std::sync::MutexGuard<'_, ()> {
        #[cfg(test)]
        match self.mutation.try_lock() {
            Ok(guard) => return guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                self.waiters
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Err(std::sync::TryLockError::Poisoned(_)) => {}
        }
        self.mutation.lock().unwrap()
    }
}

/// The writer opens only this handler's delivery gate after feeding its ACK.
/// No lookup by function name takes place on invocation, including delayed calls.
pub(crate) struct PublicationReceipt {
    owner: Uuid,
    pub(crate) id: Uuid,
    revision: std::sync::OnceLock<u64>,
    policy_bearing: bool,
    ready: std::sync::atomic::AtomicBool,
    /// Another registration took its place: no ACK opens it.
    retired: std::sync::atomic::AtomicBool,
    /// Wakes the calls that wait for `ready` or `retired`.
    settled: tokio::sync::Notify,
}

/// The `fx` of a worker's register, with the limits it gives to the calls of the worker.
pub(crate) type AnnouncedFx = (crate::fx::WorkerFx, Option<iii_fx_policy::ScopeLimit>);

/// A handler and, when limits were checked before the call, the context of that call.
type FoundHandler = (
    Arc<crate::function::HandlerFn>,
    Option<crate::observer::InvocationCtx>,
);

impl PublicationReceipt {
    fn new(worker: &WorkerConnection, id: Uuid, policy_bearing: bool) -> Arc<Self> {
        Arc::new(Self {
            owner: worker.id,
            id,
            revision: std::sync::OnceLock::new(),
            policy_bearing,
            ready: std::sync::atomic::AtomicBool::new(false),
            retired: std::sync::atomic::AtomicBool::new(false),
            settled: tokio::sync::Notify::new(),
        })
    }

    /// The worker has the ACK: calls that need this registration may go to it.
    fn open(&self) {
        self.ready.store(true, std::sync::atomic::Ordering::Release);
        self.settled.notify_waiters();
    }

    fn retire(&self) {
        self.retired
            .store(true, std::sync::atomic::Ordering::Release);
        self.settled.notify_waiters();
    }

    /// Waits until the ACK opens it, or another takes its place.
    async fn is_settled(&self) {
        loop {
            // Before the read, so a change in between is not missed.
            let settled = self.settled.notified();
            if self.ready.load(std::sync::atomic::Ordering::Acquire)
                || self.retired.load(std::sync::atomic::Ordering::Acquire)
            {
                return;
            }
            settled.await;
        }
    }

    fn pending(receipt: &Option<Arc<Self>>) -> Option<Arc<Self>> {
        receipt
            .as_ref()
            .filter(|r| !r.ready.load(std::sync::atomic::Ordering::Acquire))
            .cloned()
    }

    // Called inside the invocation future: encoded delivery installs its FX
    // context when polled, not when the future is constructed.
    // The wait for the ACK is before the check of the call: `FxGraphs::unacknowledged`.
    fn refusal(&self, invocation_id: Option<Uuid>) -> Option<ErrorBody> {
        if self.ready.load(std::sync::atomic::Ordering::Acquire)
            || !(self.policy_bearing
                || crate::observer::InvocationCtx::current()
                    .is_some_and(|ctx| ctx.needs_publication()))
        {
            return None;
        }
        crate::invocation::mark_fx_delivery_denied(invocation_id);
        Some(ErrorBody::new(
            "FX_DENIED",
            "Function publication has not been acknowledged",
        ))
    }
}

type PublicationGates = DashMap<(String, String), (Arc<PublicationGate>, usize)>;

struct PublicationRequest<'a> {
    gates: &'a PublicationGates,
    key: (String, String),
    gate: Arc<PublicationGate>,
    sequence: u64,
}

impl<'a> PublicationRequest<'a> {
    fn new(gates: &'a PublicationGates, key: (String, String)) -> Self {
        let mut entry = gates.entry(key.clone()).or_default();
        entry.1 += 1;
        let gate = entry.0.clone();
        let sequence = gate.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        drop(entry);
        Self {
            gates,
            key,
            gate,
            sequence,
        }
    }
}

impl Drop for PublicationRequest<'_> {
    fn drop(&mut self) {
        self.gates.remove_if_mut(&self.key, |_, (_, users)| {
            *users -= 1;
            *users == 0
        });
    }
}

/// One-shot scheduling point between the permission check of a call and its handler: for the
/// real SDK publication handoff test, and for the ownership check of a sealed listing.
#[cfg(test)]
pub(crate) struct AdmittedCallPause {
    pub(crate) function_id: String,
    pub(crate) used: std::sync::atomic::AtomicBool,
    pub(crate) admitted: tokio::sync::Notify,
    pub(crate) release: tokio::sync::Notify,
}

#[cfg(test)]
impl AdmittedCallPause {
    async fn hold(&self, function_id: &str) {
        if self.function_id == function_id
            && !self.used.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            self.admitted.notify_one();
            self.release.notified().await;
        }
    }
}

#[derive(Clone)]
pub struct Engine {
    pub worker_registry: Arc<WorkerConnectionRegistry>,
    pub runtime_workers: Arc<DashMap<String, RuntimeWorkerInfo>>,
    pub functions: Arc<FunctionsRegistry>,
    pub service_registry: Arc<ServicesRegistry>,
    pub invocations: Arc<InvocationHandler>,
    pub channel_manager: Arc<ChannelManager>,
    /// Observers (`iii.observe`): registry, routed hook and activations.
    pub observers: Arc<crate::observer::ObserverRegistry>,
    /// The engine's own workers listening to their configuration entry
    /// (`iii-observability`, `iii-stream`).
    pub configuration_listeners:
        Arc<crate::workers::configuration::listeners::ConfigurationListeners>,
    /// The configuration of every worker listener, for as long as the listener
    /// or a session it admitted lives. See [`Engine::add_listener`].
    listeners: Arc<std::sync::RwLock<Vec<std::sync::Weak<WorkerManagerConfig>>>>,
    /// Records the current owning WS worker for each registered function,
    /// keyed by `(namespace, function_id)` to match `FunctionsRegistry`.
    /// Populated when a worker sends `Message::RegisterFunction`; used by
    /// `cleanup_worker` and `remove_worker_registrations` to atomically skip
    /// removal of registrations that have been overwritten by a different,
    /// still-live worker (the fast-restart race). In-process workers do not
    /// populate this map, so the absence of an entry means "no WS owner."
    ///
    /// The namespace is part of the key, not decoration: keying by bare id
    /// would let a worker in one namespace take the lease on an id another
    /// namespace's worker legitimately owns, leaving the loser's registration
    /// orphaned when it disconnects (its CAS release would never match).
    ///
    /// The value carries the owning worker plus the [`InvocationKind`] it
    /// registered under. Regular and HTTP-invocation registrations share this
    /// ONE map (and one `FunctionsRegistry`), so claim and release are a single
    /// `DashMap` entry operation — check-and-write atomic by construction. Two
    /// concurrent claims of the same key, one Regular and one External, cannot
    /// both observe a free lease: whichever wins the entry lock is seen by the
    /// other. The `kind` records how the current owner registered so a release
    /// can branch on it if needed; the CAS key for release is the owner id.
    pub(crate) function_owners: Arc<DashMap<(String, String), (Uuid, InvocationKind)>>,
    fx_graphs: Arc<fx_graph::FxGraphs>,
    /// In-flight publication order, independent of the ownership map.
    publication_gates: Arc<PublicationGates>,
    /// Only current negotiated receipts; never used to select or stamp a delivery.
    publication_ids: Arc<DashMap<(String, String), Arc<PublicationReceipt>>>,
    publication_revision: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(test)]
    pause_prepared_http: Option<(Uuid, Arc<tokio::sync::Notify>)>,
    #[cfg(test)]
    pub(crate) pause_admitted_call: Option<Arc<AdmittedCallPause>>,
    /// The same, between the lookup of the handler and the permission check.
    #[cfg(test)]
    pub(crate) pause_found_call: Option<Arc<AdmittedCallPause>>,
    #[cfg(test)]
    pause_after_claim: Option<(Uuid, Arc<tokio::sync::Notify>)>,
    /// Records the current owning WS connection for each live worker name,
    /// keyed by `(namespace, worker_name)`. Populated when a worker sends
    /// `engine::workers::register` (see `claim_worker_name`) and CAS-released by
    /// `cleanup_worker`. One live name per namespace: a second live connection
    /// claiming a name already held is rejected and closed. A lease held by a
    /// worker that has gone away — or whose connection is tearing down — is
    /// taken over, so a worker restart reclaims its own name.
    pub(crate) worker_name_owners: Arc<DashMap<(String, String), Uuid>>,
    /// Woken whenever a worker-name lease is released, for the connections
    /// waiting for a name (`worker_name_conflict: wait`).
    worker_names_released: Arc<tokio::sync::Notify>,
    /// The workers whose callers wait for the next one (`engine::workers::handover`, `pause`).
    pauses: Arc<std::sync::RwLock<Vec<Arc<pause::Pause>>>>,
    /// How many there are, so that no call looks when there is none.
    pauses_open: Arc<std::sync::atomic::AtomicUsize>,
    /// The worker names being handed to a replacement (`engine::workers::handover`).
    handovers: Arc<DashMap<(String, String), handover::Handover>>,
    /// The handovers that moved their name, so that a lost answer can be told apart.
    completed_handovers: Arc<dashmap::DashSet<String>>,
    /// The connections a handover replaced, with their reattach tokens: one that reconnects is
    /// replaced still.
    replaced_workers: Arc<std::sync::Mutex<std::collections::VecDeque<(Uuid, Uuid)>>>,
    /// Namespace resolution state per WS connection, seeded by
    /// `begin_namespace_resolution` when the connection is accepted and dropped
    /// by `cleanup_worker`. A connection with no entry here (in-process
    /// workers, direct `router_msg` callers) never buffers.
    namespace_states: Arc<DashMap<Uuid, NamespaceState>>,
    /// The per-connection namespace-grace timer task, so it can be cancelled the
    /// moment the namespace is fixed (`engine::workers::register`), the worker is
    /// rejected, or the connection tears down — instead of lingering (with its
    /// `engine`/`worker` clones) for the full grace, or, worse, firing after a
    /// rejection and draining a rejected worker's buffered registrations.
    namespace_grace_tasks: Arc<NamespaceGraceTasks>,
    pub(crate) active_scope: Arc<std::sync::Mutex<Option<crate::workers::reload::ScopeBuilder>>>,
    /// Registration namespace grace in milliseconds, resolved from the global
    /// engine config by `EngineBuilder::build`. Read through
    /// [`Engine::registration_namespace_grace`], where the `III_NAMESPACE_GRACE_MS`
    /// env var takes precedence and an unset lock falls back to the 5s default.
    registration_namespace_grace_ms: Arc<std::sync::OnceLock<u64>>,
    /// The record of what workers do through the engine, and the mocks that
    /// answer calls: both only while an `iii-calls-record` worker runs.
    pub(crate) calls: Arc<crate::workers::calls_record::CallRecord>,
    /// iii fx: the seal control and the live bindings of sealed runs.
    pub fx_seal: Arc<crate::fx::seal::SealRegistry>,
    /// Who the workers of the mesh are.
    pub identities: Arc<crate::identity::Identities>,
}

crate::thread_safe::thread_safe!(Engine {
    worker_registry,
    runtime_workers,
    functions,
    service_registry,
    invocations,
    channel_manager,
    observers,
    configuration_listeners,
    function_owners,
    fx_graphs,
    publication_gates,
    publication_ids,
    publication_revision,
    #[cfg(test)]
    pause_prepared_http,
    #[cfg(test)]
    pause_admitted_call,
    #[cfg(test)]
    pause_found_call,
    #[cfg(test)]
    pause_after_claim,
    worker_name_owners,
    worker_names_released,
    pauses,
    pauses_open,
    handovers,
    completed_handovers,
    replaced_workers,
    namespace_states,
    namespace_grace_tasks,
    active_scope,
    registration_namespace_grace_ms,
    calls,
    fx_seal,
    identities,
    listeners,
});

fn invalid_invoke_namespace() -> ErrorBody {
    ErrorBody::new(
        crate::protocol::INVALID_NAMESPACE,
        blank_namespace_message("namespace"),
    )
}

pub(crate) fn restricted_middleware_refusal() -> ErrorBody {
    ErrorBody::new(
        "FX_DENIED",
        "This route does not support restricted FX continuations",
    )
}

fn restricted_http_refusal() -> ErrorBody {
    ErrorBody::new(
        "FX_DENIED",
        "HTTP worker transport cannot carry a restricted delivery context",
    )
}

fn resolve_registration_id(worker: &WorkerConnection, id: &str) -> String {
    if let Some(prefix) = worker
        .session
        .as_ref()
        .and_then(|s| s.function_registration_prefix.as_ref())
    {
        format!("{prefix}::{id}")
    } else {
        id.to_string()
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    /// [`EngineTrait::register_function_ns`], with the effects that a worker
    /// registered for the function (iii fx).
    pub(crate) fn register_function_with_effects(
        &self,
        namespace: &str,
        request: RegisterFunctionRequest,
        handler: Box<dyn FunctionHandler + Send + Sync>,
        effects: Option<Arc<crate::fx::FunctionEffects>>,
    ) {
        self.register_function_with_receipt(namespace, request, handler, effects, None);
    }

    fn register_function_with_receipt(
        &self,
        namespace: &str,
        request: RegisterFunctionRequest,
        handler: Box<dyn FunctionHandler + Send + Sync>,
        effects: Option<Arc<crate::fx::FunctionEffects>>,
        receipt: Option<Arc<PublicationReceipt>>,
    ) {
        let RegisterFunctionRequest {
            function_id,
            description,
            request_format,
            response_format,
            metadata,
        } = request;

        let handler_arc: Arc<dyn FunctionHandler + Send + Sync> = handler.into();
        let handler_function_id = function_id.clone();
        // A handler that sends its input on as JSON text takes it already
        // encoded as well: what an observer activation's argument is.
        let encoded_handler = handler_arc.takes_encoded().then(|| {
            let handler_arc = handler_arc.clone();
            let handler_function_id = function_id.clone();
            let receipt = receipt.clone();
            let forward_to = handler_arc.forward_to();
            let run: Box<crate::function::EncodedHandlerFn> =
                Box::new(move |invocation_id, input, _session, metadata| {
                    let pending = PublicationReceipt::pending(&receipt);
                    let handler = handler_arc.clone();
                    let path = handler_function_id.clone();
                    Box::pin(async move {
                        if let Some(pending) = pending
                            && let Some(error) = pending.refusal(invocation_id)
                        {
                            return FunctionResult::Failure(error);
                        }
                        handler
                            .handle_encoded(invocation_id, path, input, metadata)
                            .await
                    })
                });
            Arc::new(crate::function::EncodedHandler { run, forward_to })
        });

        let function = Function {
            handler: Arc::new(move |invocation_id, input, _session, metadata| {
                let pending = PublicationReceipt::pending(&receipt);
                let handler = handler_arc.clone();
                let path = handler_function_id.clone();
                Box::pin(async move {
                    if let Some(pending) = pending
                        && let Some(error) = pending.refusal(invocation_id)
                    {
                        return FunctionResult::Failure(error);
                    }
                    handler
                        .handle_function(invocation_id, path, input, metadata)
                        .await
                })
            }),
            encoded_handler,
            _function_id: function_id.clone(),
            _description: description,
            request_format,
            response_format,
            metadata,
            effects,
        };

        let requires_fx_publication = fx_graph::PUBLICATION
            .try_with(|p| {
                p.namespace == namespace && p.function_id == function_id && p.policy.is_some()
            })
            .unwrap_or(false);
        self.functions.register_function_with_fx_ns(
            namespace,
            function_id,
            function,
            requires_fx_publication,
        );
        crate::workers::telemetry::collector::track_function_registered();
    }

    pub fn new() -> Self {
        let active_scope = Arc::new(std::sync::Mutex::new(None));
        let worker_registry = Arc::new(WorkerConnectionRegistry::new());
        let functions = Arc::new(FunctionsRegistry::with_scope(active_scope.clone()));
        let invocations = Arc::new(InvocationHandler::new());
        let observers = Arc::new(crate::observer::ObserverRegistry::new());
        let calls = Arc::new(calls_record::CallRecord::default());
        let function_owners = Arc::new(DashMap::new());
        let fx_graphs = Arc::new(fx_graph::FxGraphs::new(&functions));
        let identities: Arc<crate::identity::Identities> = Arc::default();
        let publication_ids = fx_graphs.receipts();
        observers.attach(crate::observer::Deps {
            functions: functions.clone(),
            workers: worker_registry.clone(),
            invocations: Arc::downgrade(&invocations),
            function_owners: Arc::clone(&function_owners),
            fx: fx_graphs.clone(),
            calls: calls.clone(),
            identities: identities.clone(),
        });
        invocations.set_observers(observers.clone());
        invocations.set_audit(fx_graphs.clone());
        // Weak: the registry is owned by this engine through `observers`.
        let listener = Arc::downgrade(&observers);
        let graph_listener = fx_graphs.clone();
        let owners = function_owners.clone();
        let workers = Arc::downgrade(&worker_registry);
        let registry = Arc::downgrade(&functions);
        functions.set_observer_listener(Arc::new(
            move |change: crate::function::FunctionChange,
                  namespace: &str,
                  function_id: &str,
                  handler: &Arc<crate::function::HandlerFn>| {
                use crate::function::FunctionChange;

                let workers = workers.upgrade();
                let changed = match change {
                    FunctionChange::Registered => {
                        let changed = registry
                            .upgrade()
                            .zip(workers.as_ref())
                            .map(|(functions, workers)| {
                                graph_listener.publish(
                                    namespace,
                                    function_id,
                                    handler,
                                    &functions,
                                    &owners,
                                    workers,
                                )
                            })
                            .unwrap_or_default();
                        FunctionsRegistry::finish_fx_publication(handler);
                        changed
                    }
                    FunctionChange::Unregistered => {
                        graph_listener.unpublish(namespace, function_id, handler)
                    }
                };
                if let Some(observers) = listener.upgrade() {
                    observers.on_function_change(change, namespace, function_id);
                    if let Some(workers) = workers {
                        // The graph keeps its answer for a function that is gone: an observer
                        // that names it waits.
                        let own = (changed.own
                            || workers.has_fx_scope() && observers.names(namespace, function_id))
                        .then_some(namespace);
                        for namespace in own
                            .into_iter()
                            .chain(changed.others.iter().map(String::as_str))
                        {
                            fx_graph::refresh_namespace(
                                &observers,
                                &workers,
                                &graph_listener,
                                namespace,
                            );
                        }
                    }
                }
            },
        ));
        // From the first registration on, the graph reads live seals and breaches: a
        // breach that the table loads at start applies before any sync.
        let fx_seal: Arc<crate::fx::seal::SealRegistry> = Arc::default();
        fx_graphs.attach_seals(&fx_seal, &worker_registry);
        Self {
            worker_registry,
            runtime_workers: Arc::new(DashMap::new()),
            functions,
            service_registry: Arc::new(ServicesRegistry::new()),
            invocations,
            channel_manager: Arc::new(ChannelManager::new()),
            observers,
            configuration_listeners: Arc::new(Default::default()),
            listeners: Arc::default(),
            function_owners,
            fx_graphs,
            publication_gates: Arc::default(),
            publication_ids,
            publication_revision: Arc::default(),
            #[cfg(test)]
            pause_prepared_http: None,
            #[cfg(test)]
            pause_admitted_call: None,
            #[cfg(test)]
            pause_found_call: None,
            #[cfg(test)]
            pause_after_claim: None,
            worker_name_owners: Arc::new(DashMap::new()),
            worker_names_released: Arc::new(tokio::sync::Notify::new()),
            pauses: Default::default(),
            pauses_open: Default::default(),
            handovers: Arc::new(DashMap::new()),
            completed_handovers: Default::default(),
            replaced_workers: Default::default(),
            namespace_states: Arc::new(DashMap::new()),
            namespace_grace_tasks: Arc::new(DashMap::new()),
            active_scope,
            registration_namespace_grace_ms: Arc::new(std::sync::OnceLock::new()),
            calls,
            fx_seal,
            identities,
        }
    }

    /// The effective registration namespace grace. Precedence: the
    /// `III_NAMESPACE_GRACE_MS` env var (runtime override), then the value
    /// resolved from the global engine config by `EngineBuilder::build`,
    /// then [`REGISTRATION_NAMESPACE_GRACE`] (5s).
    pub fn registration_namespace_grace(&self) -> Duration {
        if let Some(ms) = std::env::var("III_NAMESPACE_GRACE_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            return Duration::from_millis(ms);
        }
        match self.registration_namespace_grace_ms.get().copied() {
            Some(ms) => Duration::from_millis(ms),
            None => REGISTRATION_NAMESPACE_GRACE,
        }
    }

    /// Records the configured grace in milliseconds. Called once by
    /// `EngineBuilder::build`; later calls are ignored (OnceLock semantics).
    pub fn set_registration_namespace_grace_ms(&self, ms: u64) {
        let _ = self.registration_namespace_grace_ms.set(ms);
    }

    pub fn upsert_runtime_worker(&self, worker: RuntimeWorkerInfo) {
        self.runtime_workers.insert(worker.id.clone(), worker);
    }

    /// An engine module is about to register `function_id` in `namespace`
    /// itself (an engine-hosted source): the engine is that id's host. A
    /// worker that registered the id while no engine module hosted it loses
    /// it: its owner entry goes, so its teardown leaves the engine's
    /// function in place, and it hears `registrationrejected`
    /// (`FUNCTION_NAMESPACE_CONFLICT`, naming no owner), as a worker that
    /// registers an id the engine hosts does.
    pub(crate) fn publish_engine_source(
        &self,
        namespace: &str,
        function_id: &str,
        publish: impl FnOnce(),
    ) {
        let request = PublicationRequest::new(
            &self.publication_gates,
            (namespace.into(), function_id.into()),
        );
        fx_graph::defer_refresh(|| {
            let _mutation = request.gate.mutation.lock().unwrap();
            self.release_to_engine(namespace, function_id);
            publish();
        });
    }

    /// Stamped snapshots have an engine-issued revision as well as a peer-issued
    /// UUID. Even a peer reusing a UUID cannot open B's gate with A's queued ACK.
    /// Observer deltas continue from the snapshot revision as usual.
    // `try_update` needs Rust 1.95; the documented minimum is 1.91.
    #[allow(deprecated)]
    pub(crate) fn registration_revision(&self, receipt: &PublicationReceipt, minimum: u64) -> u64 {
        *receipt.revision.get_or_init(|| {
            use std::sync::atomic::Ordering::Relaxed;
            let previous = self
                .publication_revision
                .fetch_update(Relaxed, Relaxed, |last| Some((last + 1).max(minimum)))
                .expect("revision update is unconditional");
            (previous + 1).max(minimum)
        })
    }

    /// A late feature declaration has only a name, not a registration attempt.
    /// Revalidate the regular lease and announce under the publication lock; an
    /// HTTP handoff or same-owner replacement cannot split the check and the ACK.
    pub(crate) fn catch_up_registration(
        &self,
        worker: &WorkerConnection,
        namespace: &str,
        function_id: &str,
    ) {
        let request = PublicationRequest::new(
            &self.publication_gates,
            (namespace.to_owned(), function_id.to_owned()),
        );
        let _mutation = request.gate.mutation.lock().unwrap();
        if self.function_owners.get(&request.key).as_deref()
            != Some(&(worker.id, InvocationKind::Regular))
            || self.publication_ids.contains_key(&request.key)
        {
            return;
        }
        // Stamped publications always announce in their own commit. Never
        // synthesize a stamped ACK from the name in a catch-up snapshot.
        self.observers
            .announce_registration(self, worker, namespace, function_id, None);
    }

    fn release_to_engine(&self, namespace: &str, function_id: &str) {
        let key = (namespace.to_string(), function_id.to_string());
        let mut publication_id = None;
        let Some((_, (owner, _))) = self.function_owners.remove_if(&key, |key, (owner, _)| {
            publication_id = self
                .publication_ids
                .remove(key)
                .and_then(|(_, receipt)| (receipt.owner == *owner).then_some(receipt.id));
            self.fx_graphs.disconnect(namespace, function_id, owner);
            self.record_release(owner, namespace, function_id);
            true
        }) else {
            return;
        };
        if let Some(module) = self
            .service_registry
            .get_service::<HttpFunctionsWorker>("http_functions")
        {
            module.http_functions().remove(&key);
        }
        tracing::warn!(
            namespace = %namespace,
            function_id = %function_id,
            worker_id = %owner,
            worker_name = %self
                .worker_registry
                .get_worker_name(&owner)
                .as_deref()
                .unwrap_or("<unknown>"),
            "'{function_id}' in namespace '{namespace}' is hosted by the engine from now on; \
             the worker that registered it loses it"
        );
        let rejected = Message::RegistrationRejected {
            code: crate::protocol::FUNCTION_NAMESPACE_CONFLICT.to_string(),
            namespace: namespace.to_string(),
            worker_name: None,
            function_id: Some(function_id.to_string()),
            owner_worker_id: String::new(),
            publication_id,
        };
        self.record_rejected(&rejected, None, || {
            self.worker_registry
                .get_worker_name(&owner)
                .unwrap_or_else(|| owner.to_string())
        });
        self.observers.notify(owner, rejected);
    }

    /// Reserves the ids the worker listener of `config` calls (see
    /// [`WorkerManagerConfig::calls`]) for as long as `config` lives: no client
    /// may register them from now on. One that holds such an id already keeps it.
    pub(crate) fn add_listener(&self, config: &Arc<WorkerManagerConfig>) {
        let mut listeners = self.listeners.write().unwrap_or_else(|e| e.into_inner());
        listeners.retain(|listener| listener.strong_count() > 0);
        listeners.push(Arc::downgrade(config));
    }

    /// The configuration of every worker listener. Their ids stay reserved
    /// while the caller holds it.
    pub(crate) fn listeners(&self) -> Vec<Arc<WorkerManagerConfig>> {
        let listeners = self.listeners.read().unwrap_or_else(|e| e.into_inner());
        listeners
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect()
    }

    /// Whether a worker listener itself calls `function_id` in `namespace`.
    pub(crate) fn a_listener_calls(&self, namespace: &str, function_id: &str) -> bool {
        let listeners = self.listeners.read().unwrap_or_else(|e| e.into_inner());
        listeners
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .any(|listener| listener.calls(namespace, function_id))
    }

    /// Whether `worker_id` came through a listener with an `rbac` section, or
    /// is not connected any more: nothing vouches for it then.
    fn is_client(&self, worker_id: &Uuid) -> bool {
        self.worker_registry
            .workers
            .get(worker_id)
            .is_none_or(|worker| {
                worker
                    .session
                    .as_ref()
                    .is_some_and(|session| session.config.rbac.is_some())
            })
    }

    pub fn remove_runtime_worker(&self, worker_id: &str) {
        self.runtime_workers.remove(worker_id);
    }

    pub fn list_runtime_workers(&self) -> Vec<RuntimeWorkerInfo> {
        self.runtime_workers
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    /// Opens a scope so that registrations made between here and
    /// [`Self::end_worker_scope`] are attributed to `worker_name`. Panics if a
    /// scope is already active -- scopes do not nest.
    ///
    /// FIXME: `active_scope` is process-wide. During the window between
    /// `begin_worker_scope` and `end_worker_scope`, a concurrent
    /// `RegisterFunction` call from an unrelated WebSocket-connected worker
    /// could be captured into this scope, causing `remove_worker_registrations`
    /// to later delete a function that doesn't belong to the scoped worker.
    /// The practical risk is low because `register_functions` is synchronous
    /// and the window is very short, but for correctness a per-worker
    /// registrar token (or equivalent isolation) should replace the global
    /// `Arc<Mutex<Option<ScopeBuilder>>>`.
    pub fn begin_worker_scope(&self, worker_name: &str) {
        let mut scope = self.active_scope.lock().expect("scope mutex poisoned");
        assert!(
            scope.is_none(),
            "begin_worker_scope called while a scope was already active"
        );
        tracing::trace!(worker = %worker_name, "begin_worker_scope");
        *scope = Some(crate::workers::reload::ScopeBuilder::new());
    }

    /// Closes the current scope and returns the registrations captured inside
    /// it. Panics if no scope is active.
    pub fn end_worker_scope(&self) -> crate::workers::reload::WorkerRegistrations {
        let mut scope = self.active_scope.lock().expect("scope mutex poisoned");
        scope
            .take()
            .expect("end_worker_scope called without active scope")
            .into_registrations()
    }

    /// Removes every registration recorded in `regs` from the engine's global
    /// registries. Used during in-process worker destroy and reload.
    ///
    /// Skips ids currently owned by a WS worker via `function_owners` (regular
    /// or HTTP-invocation, now one map) — without this, destroying an in-process
    /// worker that happened to share a function id with a connected WS worker
    /// would tear out the WS worker's live registration (or its
    /// `service_registry` entry, in the HTTP case). In-process workers
    /// themselves do not populate the owner map, so the absence of an entry is
    /// the "no WS owner" signal that means we can safely remove.
    pub fn remove_worker_registrations(&self, regs: &crate::workers::reload::WorkerRegistrations) {
        for id in &regs.function_ids {
            // In-process workers only ever register into the default namespace,
            // so only a WS owner of the *same* `(default, id)` key can be
            // clobbered by the removal below.
            let key = (DEFAULT_NAMESPACE.to_string(), id.clone());
            if self.function_owners.contains_key(&key) {
                tracing::debug!(
                    function_id = %id,
                    "Skipping in-process registration removal — a WS worker currently owns this id"
                );
                continue;
            }
            // In-process workers always register into the default namespace.
            self.remove_function_from_engine(DEFAULT_NAMESPACE, id);
        }
    }

    /// Whether `function_id` is an `engine::*` builtin the engine registered
    /// in-process. Only WS/HTTP worker registrations populate `function_owners`,
    /// so an absent entry is the "engine-owned, not worker-owned" signal that
    /// lets trusted engine builtins bypass the operator's middleware while a
    /// worker-registered `engine::foo` does not. An observer's target follows
    /// the same rule (`ObserverRegistry::middleware_key`).
    fn is_engine_owned_builtin(&self, namespace: &str, function_id: &str) -> bool {
        function_id.starts_with("engine::")
            && !self
                .function_owners
                .contains_key(&(namespace.to_string(), function_id.to_string()))
    }

    async fn send_msg(&self, worker: &WorkerConnection, msg: Message) -> bool {
        self.record_rejected(&msg, worker.fx_seal.as_deref(), || {
            self.worker_label(worker)
        });
        worker.channel.send(Outbound::Protocol(msg)).await.is_ok()
    }

    /// Records a `RegistrationRejected` the engine sends, while
    /// `iii-calls-record` runs. `bond`: the run of the receiver, which names its
    /// worker. `worker` names the receiver when it has none and the refusal
    /// names no worker. Each path that sends one calls this once.
    fn record_rejected(
        &self,
        msg: &Message,
        bond: Option<&crate::fx::seal::SealBond>,
        worker: impl FnOnce() -> String,
    ) {
        if let Message::RegistrationRejected {
            code,
            namespace,
            worker_name,
            function_id,
            ..
        } = msg
            && self.calls.is_on()
        {
            if let Some(bond) = bond
                && code == NAMESPACE_FORBIDDEN
            {
                self.record_refusal(
                    bond,
                    crate::fx::seal::check::Refusal {
                        action: calls_record::RefusedAction::Namespace,
                        namespace: Some(namespace),
                        function_id: "",
                        by: None,
                        id: None,
                    },
                );
            }
            self.calls
                .record(calls_record::CallEvent::Rejected(calls_record::Rejected {
                    at_ms: calls_record::now_ms(),
                    namespace: namespace.clone(),
                    worker: bond
                        .map(|bond| bond.worker.clone())
                        .or_else(|| worker_name.clone())
                        .unwrap_or_else(worker),
                    function_id: function_id.clone(),
                    code: code.clone(),
                }));
        }
    }

    /// [`calls_record::worker_label`] of a connection.
    fn worker_label(&self, worker: &WorkerConnection) -> String {
        calls_record::worker_label(&self.worker_registry, worker)
    }

    /// `worker` as the caller of a call in the record. `by`: what its SDK says.
    fn recorded_caller(
        &self,
        worker: &WorkerConnection,
        by: Option<&crate::protocol::Caller>,
    ) -> calls_record::Caller {
        calls_record::Caller {
            worker: self.worker_label(worker),
            proof: calls_record::proof_of(worker),
            function_id: by.and_then(|by| by.function_id.clone()),
            invocation_id: by.and_then(|by| by.invocation_id.clone()),
        }
    }

    /// The cause of a call that the engine makes for a message of `worker`. The record has the
    /// attempt from here on: ask for it before the call goes to a task of its own.
    pub(crate) fn cause_of_message(
        &self,
        why: Why,
        worker: &WorkerConnection,
        by: Option<&crate::protocol::Caller>,
    ) -> Cause {
        let caller = self.calls.is_on().then(|| self.recorded_caller(worker, by));
        let attempt = caller
            .as_ref()
            .and_then(|caller| self.calls.attempt(None, Some(why), || caller.clone()));
        Cause {
            why,
            caller,
            attempt,
        }
    }

    /// The cause of a call that an engine function makes for the call of it that runs now. With
    /// no worker behind that one, or out of its task: nobody is known.
    pub(crate) fn cause_of_invocation(&self, why: Why) -> Cause {
        let ctx = crate::observer::InvocationCtx::current().filter(|_| self.calls.is_on());
        let caller = ctx.as_ref().and_then(|ctx| {
            let worker = self.worker_registry.get_worker(&ctx.connection_id()?)?;
            Some(self.recorded_caller(&worker, ctx.caller()))
        });
        Cause {
            why,
            caller,
            attempt: None,
        }
    }

    /// Records a call that the engine itself makes, while `iii-calls-record` runs.
    pub(crate) fn record_made(&self, cause: &Cause, namespace: &str, function_id: &str) {
        if !self.calls.is_on() {
            return;
        }
        let host = self.host_of(namespace, function_id);
        if cause.attempt.is_none() && host == Some(calls_record::Host::Engine) {
            return;
        }
        self.calls
            .record(calls_record::CallEvent::Made(calls_record::Made {
                at_ms: calls_record::now_ms(),
                namespace: namespace.to_string(),
                function_id: function_id.to_string(),
                host,
                why: cause.why,
                caller: cause.caller.clone(),
                attempt: cause.attempt,
            }));
    }

    /// Who has a function now, for the record.
    fn host_of(&self, namespace: &str, function_id: &str) -> Option<calls_record::Host> {
        calls_record::host_of(
            &self.functions,
            &self.function_owners,
            &self.worker_registry,
            namespace,
            function_id,
        )
    }

    /// Direct calls that the record never holds: the seal control,
    /// which carries the control secret, and, only while the engine hosts them, the record's
    /// own (reading the record does not change it) and the fx check.
    fn never_recorded(&self, namespace: &str, function_id: &str) -> bool {
        calls_record::has_secrets(function_id)
            || (function_id.starts_with(calls_record::OWN_PREFIX)
                || fx_check::is_fx_check(namespace, function_id))
                && self.host_of(namespace, function_id) == Some(calls_record::Host::Engine)
    }

    /// Records a function a worker registered, while `iii-calls-record` runs.
    fn record_registration(&self, worker: &WorkerConnection, namespace: &str, function_id: &str) {
        if self.calls.is_on() {
            self.calls.record(calls_record::CallEvent::Register(
                calls_record::Registered {
                    at_ms: calls_record::now_ms(),
                    namespace: namespace.to_string(),
                    function_id: function_id.to_string(),
                    worker: self.worker_label(worker),
                    proof: calls_record::proof_of(worker),
                },
            ));
        }
    }

    /// Records that a connection has a function no more, while `iii-calls-record` runs. Called
    /// with the owner entry locked: a next owner registers after it.
    fn record_release(&self, connection: &Uuid, namespace: &str, function_id: &str) {
        if !self.calls.is_on() {
            return;
        }
        let worker = self.worker_registry.get_worker(connection);
        self.calls
            .record(calls_record::CallEvent::Release(calls_record::Released {
                at_ms: calls_record::now_ms(),
                namespace: namespace.to_string(),
                function_id: function_id.to_string(),
                worker: worker.as_ref().map_or_else(
                    || connection.to_string(),
                    |worker| self.worker_label(worker),
                ),
                proof: worker.as_ref().and_then(calls_record::proof_of),
            }));
    }

    /// Records an observer a worker made, while `iii-calls-record` runs.
    pub(crate) fn record_observer(
        &self,
        worker: &WorkerConnection,
        observer: &crate::observer::lifecycle::Observer,
    ) {
        if !self.calls.is_on() {
            return;
        }
        let (namespace, function_id) = &*observer.function;
        let (target_namespace, target_function_id) = &*observer.target;
        self.calls
            .record(calls_record::CallEvent::Observe(calls_record::Observed {
                at_ms: calls_record::now_ms(),
                observer: observer.id.clone(),
                worker: self.worker_label(worker),
                proof: calls_record::proof_of(worker),
                namespace: namespace.clone(),
                function_id: function_id.clone(),
                target_namespace: target_namespace.clone(),
                target_function_id: target_function_id.clone(),
                target_host: self.host_of(target_namespace, target_function_id),
            }));
    }

    /// Records a call a worker makes, while `iii-calls-record` runs, and
    /// answers it when a mock names it. `true`: a mock answered, and the call
    /// goes no further.
    ///
    /// A mock answers only a call that the engine would let through, of a
    /// function the engine does not host (registered or not): a namespace that is not blank, a function the
    /// caller's session may call, and a private function only for its host.
    /// It never answers a call that a listener's middleware intercepts, or a function the engine
    /// hosts, but for a worker of a check and the reads of
    /// [`iii_sandbox_contract::CHECK_MOCKED_FUNCTIONS`], each one only for a call that the seal
    /// opens. A call to a queue goes on: the queue makes the call later. The calls of
    /// [`Self::never_recorded`] are neither recorded nor mocked.
    #[allow(clippy::too_many_arguments)]
    async fn record_or_mock_call(
        &self,
        worker: &WorkerConnection,
        invocation_id: Option<Uuid>,
        function_id: &str,
        namespace: &Option<String>,
        data: &Value,
        action: Option<&crate::protocol::CallAction>,
        caller: Option<&crate::protocol::Caller>,
        allow_mock: bool,
    ) -> bool {
        if !self.calls.is_on() || self.never_recorded(effective_namespace(namespace), function_id) {
            return false;
        }
        let session = worker.session.as_ref();
        let bond = session.and_then(|session| session.fx_seal.as_ref());
        let bond = bond.filter(|bond| bond.check);
        let in_check = bond.is_some();
        // A worker's function, or a read of the engine in a check, checked as the call itself is:
        // a blank namespace, the session, and a private function's host. Each other function
        // the engine hosts does its own checks after this.
        let is_mocked_read = bond.is_some_and(|bond| {
            let is_open = || {
                let namespace = namespace.as_deref();
                self.sealed_calls_about_own_function(bond, namespace, function_id, data)
            };
            effective_namespace(namespace) == DEFAULT_NAMESPACE
                && iii_sandbox_contract::CHECK_MOCKED_FUNCTIONS.contains(&function_id)
                && (!iii_sandbox_contract::SEALED_OWN_FUNCTION_CALLS.contains(&function_id)
                    || is_open())
        });
        let allowed = !crate::protocol::is_blank_namespace(namespace)
            && (is_mocked_read
                || !self.is_engine_owned_builtin(effective_namespace(namespace), function_id))
            && session.is_none_or(|session| {
                // In a check, also an id that is closed to a worker: the mock is the
                // case's, and nothing runs.
                (in_check
                    || self.is_function_allowed(session, namespace.as_deref(), function_id))
                    // A listener's middleware sees each call first; the
                    // call it forwards can get a mock.
                    && (session.config.middleware_function_id.is_none()
                        || self.observers.hosts_privately(
                            effective_namespace(namespace),
                            function_id,
                            worker.id,
                        ))
            })
            && self
                .observers
                .route(effective_namespace(namespace), function_id, Some(worker.id))
                .is_ok();
        let enqueued = matches!(action, Some(crate::protocol::CallAction::Enqueue { .. }));
        let mock = if allow_mock && allowed && !enqueued {
            self.calls.mock_for(function_id, data)
        } else {
            None
        };
        self.calls
            .record(calls_record::CallEvent::Call(calls_record::Call {
                at_ms: calls_record::now_ms(),
                namespace: effective_namespace(namespace).to_string(),
                function_id: function_id.to_string(),
                host: self.host_of(effective_namespace(namespace), function_id),
                payload: data.clone(),
                invocation_id: invocation_id.map(|id| id.to_string()),
                caller: self.recorded_caller(worker, caller),
                observer: None,
                observing: None,
                attempt: None,
                mock: mock.as_ref().map(|(index, _)| *index),
            }));
        let Some((_, response)) = mock else {
            return false;
        };
        // Nobody waits for the answer to a `void` call, or to one without an id.
        let answer =
            invocation_id.filter(|_| !matches!(action, Some(crate::protocol::CallAction::Void)));
        if let Some(invocation_id) = answer {
            let (result, error) = response.into_parts();
            self.send_msg(
                worker,
                Message::InvocationResult {
                    invocation_id,
                    function_id: function_id.to_string(),
                    result,
                    error,
                    traceparent: None,
                    baggage: None,
                    matched: None,
                    delivered: false,
                },
            )
            .await;
        }
        true
    }

    /// Records a call that the engine of a check refuses to a worker.
    fn record_refused_call(
        &self,
        bond: &crate::fx::seal::SealBond,
        namespace: Option<&str>,
        function_id: &str,
        caller: Option<&crate::protocol::Caller>,
        data: &Value,
    ) {
        self.record_refusal(
            bond,
            crate::fx::seal::check::Refusal {
                action: calls_record::RefusedAction::Call,
                namespace,
                function_id,
                by: caller.and_then(|caller| caller.function_id.as_deref()),
                id: data.get("id").and_then(Value::as_str),
            },
        );
    }

    /// Records that the engine refused a call that `worker` sent, of a private function, while
    /// `iii-calls-record` runs. Before the caller has its answer.
    fn record_unrouted(
        &self,
        worker: &WorkerConnection,
        invocation_id: Option<Uuid>,
        namespace: &str,
        function_id: &str,
    ) {
        if !self.calls.is_on() || self.never_recorded(namespace, function_id) {
            return;
        }
        self.calls
            .record(calls_record::CallEvent::Unrouted(calls_record::Unrouted {
                at_ms: calls_record::now_ms(),
                namespace: namespace.to_string(),
                function_id: function_id.to_string(),
                invocation_id: invocation_id.map(|id| id.to_string()),
                worker: self.worker_label(worker),
                proof: calls_record::proof_of(worker),
            }));
    }

    /// The largest JSON message `worker` receives.
    fn receive_limit(worker: &WorkerConnection) -> usize {
        worker
            .receive_message_limit
            .load(std::sync::atomic::Ordering::Relaxed)
            .min(crate::workers::worker::MAX_JSON_MESSAGE_BYTES)
    }

    /// Warns that a `message_type` message of `size` bytes is larger than
    /// `worker` receives; returns whether it must upgrade its SDK to receive
    /// more.
    fn warn_too_large(
        worker: &WorkerConnection,
        size: usize,
        limit: usize,
        message_type: &str,
    ) -> bool {
        tracing::warn!(
            worker_id = %worker.id,
            version = ?worker.receive_sdk_version.read().unwrap_or_else(|error| error.into_inner()).as_ref(),
            size_bytes = size,
            limit_bytes = limit,
            message_type,
            "Outbound JSON envelope exceeds target worker receive limit"
        );
        worker
            .receive_limit_requires_upgrade
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Ends invocation `invocation_id`, whose `invokefunction` (`size`
    /// bytes) is larger than `worker` receives (`limit`), without sending it:
    /// its caller gets `payload_too_large`.
    async fn refuse_invocation(
        &self,
        worker: &WorkerConnection,
        invocation_id: Uuid,
        size: usize,
        limit: usize,
        upgrade: bool,
    ) {
        let pending = {
            let mut ids = worker.invocations.lock();
            let Some(execution) = worker.unsent_execution(&invocation_id) else {
                return;
            };
            let generation = execution.generation;
            if ids.get(&invocation_id) == Some(&generation) {
                ids.remove(&invocation_id);
            }
            worker.forget_inflight_depth(&invocation_id);
            self.invocations.take_generation(&invocation_id, generation)
        };
        if let Some(invocation) = pending {
            if let Some(caller_id) = invocation.worker_id
                && let Some(caller) = self.worker_registry.get_worker(&caller_id)
            {
                caller.forget_generation(&invocation_id, invocation.generation);
            }
            // An observer activation's observer counts a `TOO_LARGE`
            // drop rather than the target's error.
            self.observers.refused_send(invocation_id, size, limit);
            invocation.complete(crate::invocation::Completion::from(Err(
                payload_too_large_error(size, limit, upgrade),
            )));
        }
    }

    /// Feeds one message of a batch, or flushes and stops at a terminal worker
    /// rejection. Oversized messages are handled by the outbound size guard.
    async fn feed_outbound<S>(
        &self,
        worker: &WorkerConnection,
        sink: &mut S,
        outbound: Outbound,
        peer: SocketAddr,
    ) -> Result<ControlFlow<()>, S::Error>
    where
        S: futures_util::Sink<WsMessage> + Unpin,
    {
        use crate::workers::worker::worker_socket::{feed_encoded, feed_json};
        let (message, flushed) = match outbound {
            Outbound::Protocol(message) => (message, None),
            Outbound::RegistrationRejection { message, flushed } => (message, Some(flushed)),
            Outbound::Invoke {
                invocation_id,
                frame,
            } => {
                if let Some(frame) = self.guard_invoke_frame(worker, invocation_id, frame).await {
                    feed_encoded(sink, frame).await?;
                }
                return Ok(ControlFlow::Continue(()));
            }
            Outbound::Answer(frame) => {
                if frame.len() <= Self::receive_limit(worker) {
                    feed_json(sink, frame).await?;
                    return Ok(ControlFlow::Continue(()));
                }
                match serde_json::from_str(&frame) {
                    // The size guard below answers the caller instead.
                    Ok(message) => (message, None),
                    Err(err) => {
                        tracing::error!(peer = %peer, error = ?err, "answer frame does not decode");
                        return Ok(ControlFlow::Continue(()));
                    }
                }
            }
            Outbound::Raw(frame) => {
                sink.feed(frame).await?;
                return Ok(ControlFlow::Continue(()));
            }
        };
        let payload = match serde_json::to_string(&message) {
            Ok(payload) => self.guard_outbound(worker, message, payload).await,
            Err(err) => {
                tracing::error!(peer = %peer, error = ?err, "serialize error");
                None
            }
        };
        let fed = if let Some((message, payload)) = payload {
            // Pin before the write. A replacement while the sink is pending
            // must not be enabled by the old ACK, even on the same connection.
            let receipt = match &message {
                Message::FunctionRegistered {
                    id,
                    namespace,
                    revision,
                    publication_id: Some(id_on_wire),
                    ..
                } => self
                    .publication_ids
                    .get(&(namespace.clone(), id.clone()))
                    .filter(|r| {
                        r.owner == worker.id
                            && r.id == *id_on_wire
                            && r.revision.get() == Some(revision)
                    })
                    .map(|r| Arc::clone(r.value())),
                _ => None,
            };
            feed_json(sink, payload).await?;
            if let Some(receipt) = receipt {
                receipt.open();
            }
            true
        } else {
            false
        };
        if let Some(flushed) = flushed {
            // `send` flushes the rejection before completing the Close write.
            // A failed write drops the acknowledgment instead of signaling it.
            sink.send(WsMessage::Close(None)).await?;
            if fed {
                let _ = flushed.send(());
            }
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    }

    /// [`Self::guard_outbound`] for an encoded `invokefunction` frame.
    async fn guard_invoke_frame(
        &self,
        worker: &WorkerConnection,
        invocation_id: Option<Uuid>,
        frame: crate::invocation::encoded::EncodedJson,
    ) -> Option<crate::invocation::encoded::EncodedJson> {
        let size = frame.len();
        let limit = Self::receive_limit(worker);
        if size <= limit {
            return Some(frame);
        }
        let upgrade = Self::warn_too_large(worker, size, limit, "InvokeFunction");
        if let Some(invocation_id) = invocation_id {
            self.refuse_invocation(worker, invocation_id, size, limit, upgrade)
                .await;
        }
        None
    }

    async fn guard_outbound(
        &self,
        worker: &WorkerConnection,
        msg: Message,
        serialized: String,
    ) -> Option<(Message, String)> {
        let size = serialized.len();
        let limit = Self::receive_limit(worker);
        if size <= limit {
            return Some((msg, serialized));
        }

        let upgrade = Self::warn_too_large(worker, size, limit, protocol_message_type(&msg));
        match msg {
            Message::InvokeFunction {
                invocation_id: Some(invocation_id),
                ..
            } => {
                self.refuse_invocation(worker, invocation_id, size, limit, upgrade)
                    .await;
                None
            }
            Message::InvocationResult {
                invocation_id,
                function_id,
                traceparent,
                baggage,
                ..
            } => {
                let fallback = Message::InvocationResult {
                    invocation_id,
                    function_id,
                    result: None,
                    error: Some(payload_too_large_error(size, limit, upgrade)),
                    traceparent,
                    baggage,
                    matched: None,
                    delivered: false,
                };
                let fallback_payload = serde_json::to_string(&fallback).ok()?;
                (fallback_payload.len() <= limit).then_some((fallback, fallback_payload))
            }
            Message::InvokeFunction {
                invocation_id: None,
                ..
            } => None,
            _ => None,
        }
    }

    fn remove_function(&self, namespace: &str, function_id: &str) {
        self.functions.remove(namespace, function_id);
    }

    fn remove_function_from_engine(&self, namespace: &str, function_id: &str) {
        self.remove_function(namespace, function_id);
        self.service_registry
            .remove_function_from_services(namespace, function_id);
    }

    /// Resolves `function_id`'s handler in exactly one namespace, and names
    /// that namespace.
    ///
    /// `Some(ns)` resolves only in `ns`; `None` resolves only in
    /// [`DEFAULT_NAMESPACE`]. There is deliberately no best-fit and no
    /// cross-namespace search, and the *caller's* namespace never participates:
    /// a worker in `analytics` that invokes without naming a namespace gets the
    /// `default` function, not its own. Namespaces are a routing dimension the
    /// caller addresses explicitly, not an ambient scope — anything else makes
    /// the target of an invoke depend on who is asking, which is exactly the
    /// ambiguity namespaces exist to remove.
    ///
    /// A miss keeps the `function_not_found` code (SDKs and the `Enqueue`
    /// provider-missing DX branch both match on it) and enriches the message
    /// with the namespaces where the id *does* exist.
    fn resolve_function_handler<'a>(
        &self,
        requested_ns: Option<&'a str>,
        function_id: &str,
    ) -> Result<(&'a str, Arc<crate::function::HandlerFn>), ErrorBody> {
        let namespace = requested_ns.unwrap_or(DEFAULT_NAMESPACE);
        self.resolve_function_with(requested_ns, function_id, FunctionsRegistry::get_handler)
            .map(|handler| (namespace, handler))
    }

    pub(crate) fn is_function_allowed(
        &self,
        session: &crate::workers::worker::rbac_session::Session,
        requested_ns: Option<&str>,
        function_id: &str,
    ) -> bool {
        // Before any registry lock: it reads `function_owners`.
        if let Some(bond) = &session.fx_seal
            && !self.sealed_allows(bond, requested_ns, function_id)
        {
            return false;
        }
        self.rules_allow(session, requested_ns, function_id)
    }

    /// [`Self::is_function_allowed`] without the seal: the RBAC rules of the session.
    pub(crate) fn rules_allow(
        &self,
        session: &crate::workers::worker::rbac_session::Session,
        requested_ns: Option<&str>,
        function_id: &str,
    ) -> bool {
        let namespace = requested_ns.unwrap_or(DEFAULT_NAMESPACE);
        let check = |function: Option<&Function>| {
            crate::workers::worker::rbac_config::is_function_allowed_ref(
                function_id,
                namespace,
                session.config.rbac.as_ref(),
                &session.namespaces,
                &session.allowed_functions,
                &session.forbidden_functions,
                function,
            )
        };
        self.resolve_function_with(requested_ns, function_id, |registry, namespace, id| {
            registry.with_function(namespace, id, |function| {
                function.map(|function| check(Some(function)))
            })
        })
        .unwrap_or_else(|_| check(None))
    }

    /// `queued`: the call goes through a queue (`Enqueue`), and its consumer runs it later.
    pub(crate) fn check_invoke_permission<'a>(
        &self,
        session: &Session,
        namespace: Option<&'a str>,
        function_id: &'a str,
        data: &'a Value,
        queued: bool,
    ) -> Result<(), RefusedCall<'a>> {
        let refused = |error| RefusedCall {
            namespace,
            function_id,
            data,
            error,
        };
        self.check_standing(session, namespace, function_id, data)
            .map_err(refused)?;
        let queues_own_write = crate::fx::seal::queues_own_write(function_id, queued);
        let queues_by_caller = queued && crate::fx::seal::goes_by_caller(function_id);
        if session.fx_seal.as_ref().is_some_and(|bond| {
            (!queues_own_write
                && self.sealed_calls_own_configuration(bond, namespace, function_id, data))
                // The consumer of a queue has no sealed session to hold the answer to.
                || (!queued
                    && self.sealed_calls_about_own_function(bond, namespace, function_id, data))
        }) || (!queues_by_caller && self.is_function_allowed(session, namespace, function_id))
        {
            if function_id == ENQUEUE_PROVIDER_FUNCTION_ID {
                return self.check_queued_job(session, namespace, data);
            }
            if queued && session.limits_jobs() {
                return self
                    .check_queued_function(session, namespace, function_id)
                    .map_err(refused);
            }
            return Ok(());
        }
        // A sealed session reaches only what its seal opens: no RBAC grant changes that.
        if let Some(bond) = &session.fx_seal {
            let own = bond.calls_own_configuration(namespace, function_id, data);
            if own && let Some(unlisted) = bond.sets_unlisted_reference(function_id, data) {
                return Err(refused(crate::fx::seal::unlisted_write_refusal(&unlisted)));
            }
            let reason = if own && crate::fx::seal::SealBond::seeds_placeholder(function_id, data) {
                "the fx seal of this sealed run does not open a ${VAR} reference in \
                 initial_value"
            } else if own && queues_own_write {
                "the fx seal of this sealed run writes its own configuration entry by a call, \
                 not through a queue"
            } else if queues_by_caller {
                "the fx seal of this sealed run opens it by a call, not through a queue"
            } else {
                "the fx seal of this sealed run does not open it"
            };
            let hint = self.sealed_refusal_hint(bond, namespace, function_id);
            return Err(refused(ErrorBody::new(
                crate::protocol::FORBIDDEN,
                format!("function '{function_id}' not allowed ({reason}{hint})"),
            )));
        }
        let remediation = if queues_by_caller {
            "it goes by who calls it, so it opens by a call, not through a queue"
        } else if session.forbidden_functions.iter().any(|f| f == function_id) {
            "remove from rbac.forbidden_functions"
        } else {
            "add to rbac.expose_functions"
        };
        Err(refused(ErrorBody::new(
            crate::protocol::FORBIDDEN,
            format!("function '{}' not allowed ({})", function_id, remediation),
        )))
    }

    /// Refuses a function that the queue worker may call on its own connection and the session that
    /// queues it may not: an `engine::*` function acts for the connection that calls it, or for the
    /// whole engine, and only its host calls a private function. A seal has its own rule for the
    /// `engine::*` functions (see [`crate::fx::seal::goes_by_caller`]).
    fn check_queued_function(
        &self,
        session: &Session,
        namespace: Option<&str>,
        function_id: &str,
    ) -> Result<(), ErrorBody> {
        if session.fx_seal.is_none() && function_id.starts_with("engine::") {
            return Err(ErrorBody::new(
                crate::protocol::FORBIDDEN,
                format!(
                    "function '{function_id}' not allowed (a session with limits calls it \
                     directly, not through a queue)"
                ),
            ));
        }
        let namespace = namespace.unwrap_or(DEFAULT_NAMESPACE);
        self.observers
            .check_target_invocable(&(namespace.into(), function_id.into()))
    }

    /// The queue calls the function of `job` later, from its own connection, which has no limits
    /// of `session`. So a `session` with limits queues only what it may `enqueue`, also by a call
    /// of the provider, which `namespace` has, and no session queues a function that goes by who
    /// calls it, or that the engine cannot read.
    pub(crate) fn check_queued_job<'a>(
        &self,
        session: &Session,
        namespace: Option<&'a str>,
        job: &'a Value,
    ) -> Result<(), RefusedCall<'a>> {
        let limits = session.limits_jobs();
        let Some((target_namespace, function_id)) = crate::fx::route::target(job) else {
            // The queue worker answers for an object that names no function. It reads a list too,
            // each field by its position.
            let named = job.get("function_id").and_then(Value::as_str);
            let unread = !job.is_object()
                || named.is_some_and(|id| {
                    id == ENQUEUE_PROVIDER_FUNCTION_ID || crate::fx::seal::goes_by_caller(id)
                });
            if !limits && !unread {
                return Ok(());
            }
            let reason = if session.fx_seal.is_some() {
                "the fx seal of this sealed run opens it only for a job that names a function"
            } else if !limits {
                "it opens only for a job that the engine can read: an object, with no blank namespace"
            } else {
                "a session with limits calls it only with a job that names a function"
            };
            return Err(RefusedCall {
                namespace,
                function_id: ENQUEUE_PROVIDER_FUNCTION_ID,
                data: job,
                error: ErrorBody::new(
                    crate::protocol::FORBIDDEN,
                    format!("function '{ENQUEUE_PROVIDER_FUNCTION_ID}' not allowed ({reason})"),
                ),
            });
        };
        let data = job.get("data").unwrap_or(&Value::Null);
        if limits || crate::fx::seal::goes_by_caller(function_id) {
            return self.check_invoke_permission(
                session,
                Some(target_namespace),
                function_id,
                data,
                true,
            );
        }
        if function_id == ENQUEUE_PROVIDER_FUNCTION_ID {
            return self.check_queued_job(session, Some(target_namespace), data);
        }
        // The queue worker is trusted, and who queues the job may not be.
        self.check_standing(session, Some(target_namespace), function_id, data)
            .map_err(|error| RefusedCall {
                namespace: Some(target_namespace),
                function_id,
                data,
                error,
            })
    }

    fn invoke_middleware<'a>(
        &self,
        session: &'a Session,
        namespace: &str,
        function_id: &str,
        caller: Uuid,
    ) -> Option<&'a str> {
        session
            .config
            .middleware_function_id
            .as_deref()
            .filter(|_| {
                !self.is_engine_owned_builtin(namespace, function_id)
                    && !self
                        .observers
                        .hosts_privately(namespace, function_id, caller)
            })
    }

    /// The limits that a call of `worker` continues, once its connection had a delivery with
    /// limits. A call with no `reference` continues none when it names a delivery that this
    /// connection runs without limits, and when it has no `caller`: that is work of the worker
    /// itself, and only its own limits apply.
    ///
    /// A call that names a handler which the engine does not know passes when no delivery with
    /// limits is live here. One through an observer always does: the limits of the observer's
    /// creator and of the worker itself apply.
    fn inherited_fx_path(
        &self,
        worker: &WorkerConnection,
        reference: Option<crate::fx::context::FxReference>,
        caller: Option<&crate::protocol::Caller>,
        through_observer: bool,
    ) -> Result<Option<crate::fx::context::FxPath>, ErrorBody> {
        let resolved = worker
            .fx_bindings
            .resolve(reference, &self.connection_namespace(worker));
        if reference.is_some() || worker.fx_bindings.is_closed() {
            return resolved;
        }
        let Some(caller) = caller else {
            return Ok(None);
        };
        match worker.runs_with_limits(caller) {
            Some(false) => Ok(None),
            Some(true) => Err(crate::fx::context::unavailable()),
            None if through_observer || resolved.is_ok() => Ok(None),
            None => Err(crate::fx::context::unknown_handler()),
        }
    }

    fn resolve_function_with<T>(
        &self,
        requested_ns: Option<&str>,
        function_id: &str,
        lookup: impl Fn(&FunctionsRegistry, &str, &str) -> Option<T>,
    ) -> Result<T, ErrorBody> {
        let namespace = requested_ns.unwrap_or(DEFAULT_NAMESPACE);
        lookup(&self.functions, namespace, function_id)
            .ok_or_else(|| self.functions.not_found(namespace, function_id))
    }

    /// `caller`: the connection that calls, `None` for the engine itself.
    fn route_check<'a>(
        &'a self,
        caller: Option<Uuid>,
        session: Option<&'a Session>,
    ) -> RouteCheck<'a> {
        RouteCheck {
            functions: &self.functions,
            graphs: &self.fx_graphs,
            observers: &self.observers,
            caller,
            session,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn remember_invocation(
        &self,
        worker: &WorkerConnection,
        invocation_id: Option<Uuid>,
        function_id: &str,
        namespace: Option<&str>,
        body: Value,
        traceparent: Option<String>,
        baggage: Option<String>,
        metadata: Option<Arc<Value>>,
        caller: Option<Box<crate::protocol::Caller>>,
        observe_depth: Option<u32>,
        fx_path: Option<crate::fx::context::FxPath>,
    ) -> Result<Result<Option<Value>, ErrorBody>, RecvError> {
        tracing::debug!(
            worker_id = %worker.id,
            invocation_id = %crate::logging::display_option(&invocation_id),
            function_id = function_id,
            namespace = %namespace.unwrap_or(DEFAULT_NAMESPACE),
            traceparent = %crate::logging::display_option(&traceparent),
            baggage = %crate::logging::display_option(&baggage),
            "Remembering invocation for worker"
        );

        let called = namespace.unwrap_or(DEFAULT_NAMESPACE);
        self.wait_while_paused(called, function_id, Some(worker.id))
            .await;
        match self.resolve_function_handler(namespace, function_id) {
            // `resolved_namespace` is where the function was found: the
            // observer hook keys on it.
            Ok((resolved_namespace, mut function)) => {
                #[cfg(test)]
                if let Some(pause) = &self.pause_found_call {
                    pause.hold(function_id).await;
                }
                let check = self.route_check(Some(worker.id), worker.session.as_deref());
                let (graphs, limited) = (&self.fx_graphs, fx_path.is_some());
                let mut wait = fx_graph::AckWait::default();
                let fx_path = loop {
                    while let Some(acknowledged) =
                        graphs.unacknowledged(resolved_namespace, function_id, limited, &mut wait)
                    {
                        acknowledged.await;
                    }
                    if let Err(error) = check.enter(resolved_namespace, function_id, &mut function)
                    {
                        if error.code == crate::protocol::FORBIDDEN {
                            self.record_unrouted(
                                worker,
                                invocation_id,
                                resolved_namespace,
                                function_id,
                            );
                        }
                        return Ok(Err(error));
                    }
                    if fx_path.is_none() && !self.fx_graphs.has_policy() {
                        break None;
                    }
                    let checked = check.call_current(
                        resolved_namespace,
                        function_id,
                        &mut function,
                        fx_path.as_ref(),
                        fx_graph::RouteInput::Payload(&body),
                    );
                    match checked {
                        Ok(_)
                            if graphs.moved(
                                resolved_namespace,
                                function_id,
                                limited,
                                &function,
                                &mut wait,
                            ) => {}
                        Ok(path) => break path,
                        Err(error) => {
                            let call = Noted {
                                caller: Some(worker.id),
                                said: caller.as_deref(),
                                namespace: resolved_namespace,
                                function_id,
                                baggage: baggage.as_deref(),
                            };
                            self.fx_graphs.note_call(&call, Some(&error.code));
                            return Ok(Err(error));
                        }
                    }
                };
                if !crate::workers::telemetry::is_iii_builtin_function_id(function_id) {
                    crate::workers::telemetry::collector::mark_user_function_invoked();
                }

                let session = worker.session.clone();

                // `worker_*` is stamped from this connection (D9); the rest of
                // the caller is what its SDK asserted. A connection without
                // `observe.v1` never sends a depth: the loop guard takes the
                // deepest one it is running (a heuristic, see
                // `WorkerConnection::legacy_depth`).
                let observe_depth = match observe_depth {
                    None if !worker.features.observe_v1() => worker.inflight_depth(),
                    depth => depth,
                };
                let ctx = crate::observer::InvocationCtx::from_connection(
                    worker.id,
                    self.worker_registry.clone(),
                    caller,
                    observe_depth,
                );
                let ctx = match fx_path {
                    Some(path) => ctx.with_fx_path(path, resolved_namespace),
                    None => ctx,
                };
                #[cfg(test)]
                if let Some(pause) = &self.pause_admitted_call {
                    pause.hold(function_id).await;
                }
                // The same `FORBIDDEN` can also be the answer of a handler.
                let routed = |refused: Option<&ErrorBody>| {
                    if refused.is_some() {
                        self.record_unrouted(
                            worker,
                            invocation_id,
                            resolved_namespace,
                            function_id,
                        );
                    }
                };
                self.invocations
                    .handle_invocation_with_handler(
                        invocation_id,
                        Some(worker),
                        function_id.to_string(),
                        resolved_namespace,
                        body,
                        function,
                        traceparent,
                        baggage,
                        session,
                        metadata,
                        ctx,
                        Some(&routed),
                    )
                    .await
            }
            Err(err) => {
                tracing::error!(
                    function_id = %function_id,
                    namespace = %namespace.unwrap_or(DEFAULT_NAMESPACE),
                    "Function not found"
                );
                Ok(Err(err))
            }
        }
    }

    /// Spawns the standard invoke-function flow as a background task.
    ///
    /// When `invocation_id` is `Some`, an `InvocationResult` is sent back
    /// to the caller once the function completes.  When `None`, the call
    /// is fire-and-forget (used by the `Void` action).
    ///
    /// `namespace` is the namespace the *invoke message* asked for, not the
    /// caller connection's — see [`Self::resolve_function`].
    #[allow(clippy::too_many_arguments)]
    fn spawn_invoke_function(
        &self,
        worker: &WorkerConnection,
        function_id: String,
        namespace: Option<String>,
        mut data: Value,
        traceparent: Option<String>,
        baggage: Option<String>,
        invocation_id: Option<Uuid>,
        metadata: Option<Arc<Value>>,
        caller: Option<Box<crate::protocol::Caller>>,
        observe_depth: Option<u32>,
        fx_path: Option<crate::fx::context::FxPath>,
    ) -> tokio::task::JoinHandle<()> {
        // The canonical engine span for an invocation is the `call <fn>` span
        // opened in `InvocationHandler::handle_invocation`. We intentionally do
        // NOT open a separate `handle_invocation` span here: it produced a
        // redundant second engine SERVER span for every worker-initiated call
        // (`handle_invocation <fn>` -> `call <fn>`), doubling engine span
        // volume. A disabled span keeps the instrumented task structure intact
        // while emitting nothing.
        let span = tracing::Span::none();

        let engine = self.clone();
        let worker = worker.clone();
        crate::invocation::caller_stamp::stamp_caller(&mut data, worker.id);
        let incoming_traceparent = traceparent.clone();
        let incoming_baggage = baggage.clone();
        // Pass the incoming caller context straight through so the downstream
        // `call <fn>` span nests directly under the caller's span instead of an
        // intermediate engine wrapper.
        let downstream_traceparent = traceparent;
        let downstream_baggage = baggage;

        iii_compose_base::task::spawn(
            async move {
                let result = engine
                    .remember_invocation(
                        &worker,
                        invocation_id,
                        &function_id,
                        namespace.as_deref(),
                        data,
                        downstream_traceparent,
                        downstream_baggage,
                        metadata,
                        caller,
                        observe_depth,
                        fx_path,
                    )
                    .await;

                if let Some(invocation_id) = invocation_id {
                    let current_ctx = tracing::Span::current().context();
                    let response_traceparent =
                        inject_traceparent_from_context(&current_ctx).or(incoming_traceparent);
                    let response_baggage =
                        inject_baggage_from_context(&current_ctx).or(incoming_baggage);

                    match result {
                        Ok(result) => match result {
                            Ok(result) => {
                                tracing::Span::current().record("otel.status_code", "OK");
                                engine
                                    .send_msg(
                                        &worker,
                                        Message::InvocationResult {
                                            invocation_id,
                                            function_id,
                                            result,
                                            error: None,
                                            traceparent: response_traceparent,
                                            baggage: response_baggage,
                                            matched: None,
                                            delivered: false,
                                        },
                                    )
                                    .await;
                            }
                            Err(err) => {
                                tracing::Span::current().record("otel.status_code", "ERROR");
                                engine
                                    .send_msg(
                                        &worker,
                                        Message::InvocationResult {
                                            invocation_id,
                                            function_id,
                                            result: None,
                                            error: Some(err),
                                            traceparent: response_traceparent,
                                            baggage: response_baggage,
                                            matched: None,
                                            delivered: false,
                                        },
                                    )
                                    .await;
                            }
                        },
                        Err(err) => {
                            tracing::Span::current().record("otel.status_code", "ERROR");
                            tracing::error!(error = ?err, "Error remembering invocation");
                            engine
                                .send_msg(
                                    &worker,
                                    Message::InvocationResult {
                                        invocation_id,
                                        function_id,
                                        result: None,
                                        error: Some(ErrorBody {
                                            code: "invocation_error".into(),
                                            message: err.to_string(),
                                            stacktrace: None,
                                            details: None,
                                        }),
                                        traceparent: response_traceparent,
                                        baggage: response_baggage,
                                        matched: None,
                                        delivered: false,
                                    },
                                )
                                .await;
                        }
                    }
                }
            }
            .instrument(span),
        )
    }

    /// Starts buffering `worker`'s registrations until its namespace is known,
    /// and arms the [registration namespace grace](Engine::registration_namespace_grace)
    /// fallback.
    ///
    /// Called once per accepted WS connection. Connections that never call this
    /// (in-process workers, tests driving `router_msg` directly) keep
    /// registering immediately.
    #[doc(hidden)]
    pub fn begin_namespace_resolution(&self, worker: &WorkerConnection) {
        self.namespace_states
            .insert(worker.id, NamespaceState::Pending(VecDeque::new(), 0));

        if worker.handshake_namespace.is_some() {
            return;
        }
        let engine = self.clone();
        let worker = worker.clone();
        let grace = self.registration_namespace_grace();
        let worker_id = worker.id;
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let still_armed = armed.clone();
        let handle = iii_compose_base::task::spawn(async move {
            tokio::time::sleep(grace).await;
            if may_not_use_default(&worker) {
                engine.warn_held_registrations(&worker);
                return;
            }
            // The transition happens here, with no await before it, and only
            // while armed: a cancel either lands first (nothing drains) or
            // finds the state `Draining`. The drain then runs detached, so the
            // cancel cannot cut it short and leave `Draining` for good. It
            // loses when `engine::workers::register` resolved first: warn only
            // when it won.
            if !engine.begin_draining(&worker, DEFAULT_NAMESPACE, Some(&still_armed)) {
                return;
            }
            iii_compose_base::task::spawn(async move {
                engine.drain_connection(&worker).await;
                tracing::warn!(
                        worker_id = %worker.id,
                        grace_ms = grace.as_millis() as u64,
                        "namespace registration grace of {}ms expired without an \
                         `engine::workers::register` announce; drained this connection's \
                         buffered registrations into the `{}` namespace. To allow more time, \
                         raise the global `registration_namespace_grace_ms` config \
                         or set the `III_NAMESPACE_GRACE_MS` env var.",
                        grace.as_millis(),
                        DEFAULT_NAMESPACE,
                );
            });
        });
        self.namespace_grace_tasks
            .insert(worker_id, (handle, armed));
    }

    /// Warns when the grace period ended and `worker`, which may not use
    /// `default`, still has registrations waiting for its namespace.
    fn warn_held_registrations(&self, worker: &WorkerConnection) {
        if let Some(NamespaceState::Pending(queue, _)) =
            self.namespace_states.get(&worker.id).as_deref()
            && !queue.is_empty()
        {
            tracing::warn!(
                worker_id = %worker.id,
                held = queue.len(),
                "Holding this connection's registrations until it declares a namespace on \
                 `engine::workers::register`: its auth function does not allow it `default`"
            );
        }
    }

    /// Cancel the namespace-grace timer task for `worker_id`, if still armed.
    /// Called once the namespace is fixed by `engine::workers::register`, on a
    /// fatal registration rejection, and from `cleanup_worker` — so the timer
    /// and its captured `engine`/`worker` clones drop immediately and can never
    /// fire after the connection is done with. Distinct from
    /// [`Self::abort_namespace_resolution`], which flips the connection *state*
    /// to `Aborted`; this cancels the spawned sleep task itself.
    pub(crate) fn cancel_namespace_grace_timer(&self, worker_id: &Uuid) {
        if let Some((_, (handle, armed))) = self.namespace_grace_tasks.remove(worker_id) {
            armed.store(false, std::sync::atomic::Ordering::SeqCst);
            handle.abort();
        }
    }

    /// The namespace `worker`'s registrations belong to.
    ///
    /// Deliberately ignores `worker.namespace`. The `WorkerConnection` handed
    /// to `router_msg` and `cleanup_worker` is a snapshot taken at connect
    /// time, and `engine::workers::register` writes the namespace into the
    /// *registry's* copy, not that one — so reading the field would silently
    /// yield `None` for the entire life of every WS connection. The resolution
    /// state is the only source that reflects what the worker declared.
    ///
    /// No entry means a connection that never entered the state machine
    /// (in-process workers, direct `router_msg` callers); those have no
    /// declared namespace, so they belong in [`DEFAULT_NAMESPACE`].
    fn connection_namespace(&self, worker: &WorkerConnection) -> String {
        match self.namespace_states.get(&worker.id).as_deref() {
            Some(
                NamespaceState::Resolved(ns)
                | NamespaceState::Draining(ns, ..)
                | NamespaceState::Aborted(ns),
            ) => ns.clone(),
            // `Pending` is unreachable: `router_msg` buffers those messages
            // instead of dispatching them.
            _ => DEFAULT_NAMESPACE.to_string(),
        }
    }

    /// What the debug log shows of a call's input or result: `observability::on-log`
    /// hands that log to any observer in any namespace, so a function that refuses
    /// observers is not shown to them through it. Nor is one with no registration,
    /// which has no flag to read: its worker may be restarting, with callers still
    /// sending what it would refuse to show.
    fn loggable<'a>(
        &self,
        namespace: &str,
        function_id: &str,
        value: &'a dyn std::fmt::Debug,
    ) -> &'a dyn std::fmt::Debug {
        if self.functions.get(namespace, function_id).is_some()
            && self.observers.options(namespace, function_id).observable
        {
            value
        } else {
            &"<not observable>"
        }
    }

    /// The namespace this connection was already committed to, or `None` while it
    /// is still `Pending`. Unlike [`Self::connection_namespace`], this
    /// distinguishes "not yet fixed" (`Pending` → `None`) from "fixed to
    /// `default`" (`Some("default")`), which is what tells a *late*
    /// `engine::workers::register` (arriving after the grace timer fired) apart
    /// from the normal in-time one.
    pub(crate) fn already_fixed_namespace(&self, worker_id: &Uuid) -> Option<String> {
        match self.namespace_states.get(worker_id).as_deref() {
            Some(
                NamespaceState::Resolved(ns)
                | NamespaceState::Draining(ns, ..)
                | NamespaceState::Aborted(ns),
            ) => Some(ns.clone()),
            _ => None,
        }
    }

    /// Queues `msg` when the connection's namespace is not known yet.
    /// Returns `true` when the message was queued and must not be dispatched.
    fn buffer_until_namespace_known(&self, worker: &WorkerConnection, msg: &Message) -> bool {
        if !is_namespaced_registration(msg) {
            return false;
        }
        // Read before the state is locked: a handover is read the other way round.
        let replacing = self.replaces_a_worker(worker.id);
        let Some(mut state) = self.namespace_states.get_mut(&worker.id) else {
            return false;
        };
        match &mut *state {
            NamespaceState::Pending(queue, bytes) => {
                if worker.handshake_namespace.is_some()
                    || may_not_use_default(worker)
                    || replacing
                    || waits_for_its_name(worker)
                {
                    *bytes += serde_json::to_vec(msg).map_or(0, |encoded| encoded.len());
                    if *bytes > MAX_WAITING_REGISTRATION_BYTES
                        || queue.len() >= MAX_WAITING_REGISTRATIONS
                    {
                        tracing::warn!(
                            worker_id = %worker.id,
                            limit_bytes = MAX_WAITING_REGISTRATION_BYTES,
                            limit_messages = MAX_WAITING_REGISTRATIONS,
                            "Registrations queued before worker admission passed the limit; closing the connection"
                        );
                        // Frees the queue and swallows what follows. Ending the
                        // session runs its cleanup, which ends the wait.
                        *state = NamespaceState::Aborted(DEFAULT_NAMESPACE.to_string());
                        worker.end_session();
                        return true;
                    }
                }
                queue.push_back(msg.clone());
                true
            }
            NamespaceState::Draining(ns, _, arrivals) => {
                if !arrivals.push(msg) {
                    tracing::warn!(
                        worker_id = %worker.id,
                        limit_bytes = MAX_WAITING_REGISTRATION_BYTES,
                        limit_messages = MAX_DRAINING_REGISTRATIONS,
                        "Registrations that arrived while the queued ones are applied passed the limit; closing the connection"
                    );
                    // The namespace stays: the cleanup releases there what the
                    // drain registered.
                    let ns = std::mem::take(ns);
                    *state = NamespaceState::Aborted(ns);
                    worker.end_session();
                }
                true
            }
            NamespaceState::Resolved(_) => false,
            // Teardown has started; swallow rather than dispatch, so a late
            // message cannot register into a connection being cleaned up.
            NamespaceState::Aborted(_) => true,
        }
    }

    /// Marks the connection as torn down, so a drain racing `cleanup_worker`
    /// stops instead of registering functions cleanup has already released.
    ///
    /// Returns without effect when the connection was never tracked.
    #[doc(hidden)]
    pub fn abort_namespace_resolution(&self, worker: &WorkerConnection) {
        let Some(mut state) = self.namespace_states.get_mut(&worker.id) else {
            return;
        };
        // A connection torn down before its namespace ever resolved has no
        // declared namespace; nothing it queued will be registered, so the
        // value only has to be consistent for the teardown that follows.
        let namespace = match &*state {
            NamespaceState::Resolved(ns)
            | NamespaceState::Draining(ns, ..)
            | NamespaceState::Aborted(ns) => ns.clone(),
            NamespaceState::Pending(..) => DEFAULT_NAMESPACE.to_string(),
        };
        *state = NamespaceState::Aborted(namespace);
    }

    /// Moves the observers `previous` left suspended to `worker` once `worker`
    /// holds its worker name: its namespace resolution, which runs only after
    /// `engine::workers::register` granted the name (or the grace timer fixed
    /// `default`), takes them first. A connection refused the name, such as a
    /// frozen worker resumed after its replacement took over, never gets them
    /// back; they are disposed when their grace period ends. A connection
    /// without namespace resolution (in-process) takes them at once.
    async fn reattach_observers_when_named(
        &self,
        worker: &WorkerConnection,
        previous: Uuid,
        token: Option<String>,
    ) {
        if let Some(state) = self.namespace_states.get(&worker.id)
            && matches!(*state, NamespaceState::Pending(..))
        {
            // Under the state's guard: resolution leaves `Pending` under the
            // same lock, then takes this.
            *worker
                .pending_reattach
                .lock()
                .expect("pending reattach poisoned") = Some((previous, token));
            return;
        }
        if worker
            .cleanup_claimed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        self.observers
            .reattach(self, previous, token.as_deref(), worker)
            .await;
    }

    /// Pins the connection to `namespace` and replays everything buffered for
    /// it, in arrival order.
    ///
    /// Racing callers — `engine::workers::register` and the grace timer — are
    /// serialized by the `Pending` -> `Draining` transition below: exactly one
    /// observes `Pending`, and the loser returns without draining. First writer
    /// wins, and a connection never leaves `Draining`/`Resolved` afterwards.
    ///
    /// Both the transition and the per-message pop re-read the state, so a
    /// concurrent `abort_namespace_resolution` (i.e. `cleanup_worker`) stops
    /// the drain at the next message rather than registering into a connection
    /// that is being torn down.
    ///
    /// Returns `true` when THIS call performed the `Pending` -> `Draining`
    /// transition (i.e. won the race). The grace timer uses this to warn only
    /// when the timeout actually fired — never when `engine::workers::register`
    /// resolved the namespace first.
    #[doc(hidden)]
    pub async fn resolve_connection_namespace(
        &self,
        worker: &WorkerConnection,
        namespace: &str,
    ) -> bool {
        if !self.begin_draining(worker, namespace, None) {
            return false;
        }
        self.drain_connection(worker).await;
        true
    }

    /// The `Pending` -> `Draining` transition, under the state's lock. The
    /// grace timer passes its `armed` flag: a cancel that cleared it first
    /// wins, and one that comes after finds the state `Draining`.
    fn begin_draining(
        &self,
        worker: &WorkerConnection,
        namespace: &str,
        armed: Option<&std::sync::atomic::AtomicBool>,
    ) -> bool {
        let Some(mut state) = self.namespace_states.get_mut(&worker.id) else {
            return false;
        };
        let NamespaceState::Pending(queue, _) = &mut *state else {
            return false;
        };
        if armed.is_some_and(|armed| !armed.load(std::sync::atomic::Ordering::SeqCst)) {
            return false;
        }
        let queue = std::mem::take(queue);
        *state = NamespaceState::Draining(namespace.to_string(), queue, Arrivals::default());
        true
    }

    /// Replays what was buffered for a connection [`Self::begin_draining`]
    /// moved to `Draining`.
    async fn drain_connection(&self, worker: &WorkerConnection) {
        // Before the drain: the replayed `observe`s in the queue find their
        // observers already moved to this connection, unless it is already
        // being torn down.
        let reattach = worker
            .pending_reattach
            .lock()
            .expect("pending reattach poisoned")
            .take()
            .filter(|_| {
                !worker
                    .cleanup_claimed
                    .load(std::sync::atomic::Ordering::SeqCst)
            });
        if let Some((previous, token)) = reattach {
            self.observers
                .reattach(self, previous, token.as_deref(), worker)
                .await;
        }

        let pending = std::mem::take(
            &mut *worker
                .removed_messages_pending
                .lock()
                .expect("pending warnings poisoned"),
        );
        for (index, peer) in pending {
            self.warn_removed_frame(worker, peer, index);
        }

        tracing::debug!(
            worker_id = %worker.id,
            "Connection namespace resolved; draining buffered registrations"
        );

        loop {
            // The map guard is taken and dropped around each message, never
            // held across the dispatch await: messages arriving mid-drain must
            // be able to append to the queue we are consuming.
            let next = {
                let Some(mut state) = self.namespace_states.get_mut(&worker.id) else {
                    return;
                };
                let NamespaceState::Draining(ns, queue, arrivals) = &mut *state else {
                    return;
                };
                match queue.pop_front().or_else(|| arrivals.pop()) {
                    Some(msg) => msg,
                    None => {
                        // Publish `Resolved` only with an empty queue, so no
                        // arrival can bypass the drain and overtake it.
                        *state = NamespaceState::Resolved(ns.clone());
                        return;
                    }
                }
            };

            // Behavior change worth naming: on the direct path a failing
            // registration propagates out of `router_msg` via `?` and drops the
            // connection. A buffered one cannot — the drain runs on the
            // `engine::workers::register` task (or the grace timer), where
            // there is no connection to drop and returning early would strand
            // every message still queued behind this one. So the drain logs and
            // continues, and one bad registration no longer kills a worker that
            // happened to register before its namespace was known.
            if let Err(err) = self.dispatch_msg(worker, &next).await {
                tracing::warn!(
                    worker_id = %worker.id,
                    error = ?err,
                    "Buffered registration failed to apply"
                );
            }
        }
    }

    /// Routes one frame read from a worker's socket. A report is taken by
    /// value: its payloads move into the activations instead of being copied.
    async fn route_frame(
        &self,
        worker: &WorkerConnection,
        msg: Message,
        hold: &mut crate::observer::ReportHold,
        admission: &mut Option<FxAdmission>,
    ) -> anyhow::Result<()> {
        match msg {
            Message::InvocationsObserved { items } => {
                let full = self.observers.report(
                    worker.id,
                    &self.connection_namespace(worker),
                    &worker.routed_answers,
                    items,
                );
                // Backpressure: nothing more is read from this worker until
                // the queues its report overflowed have room again, and at
                // most four fifths of the time (`hold`).
                if !full.is_empty() {
                    self.observers.wait_for_room(hold, &full).await;
                }
                Ok(())
            }
            // A (un)registration made while the worker handles an activation
            // is part of that chain: `engine::on-functions-changed` takes its
            // depth (see `WorkerConnection::inflight_depth`).
            msg @ (Message::RegisterFunction { .. } | Message::UnregisterFunction { .. }) => {
                match worker.inflight_depth() {
                    Some(depth) => {
                        crate::observer::InvocationCtx::scope(
                            Arc::new(crate::observer::InvocationCtx::engine_internal_at(depth)),
                            self.router_msg_owned(worker, msg),
                        )
                        .await
                    }
                    None => self.router_msg_owned(worker, msg).await,
                }
            }
            msg @ Message::InvokeFunction { .. } => {
                self.dispatch_msg_taken(worker, Cow::Owned(msg), Some(admission))
                    .await
            }
            msg => self.router_msg_owned(worker, msg).await,
        }
    }

    #[doc(hidden)]
    pub async fn router_msg(&self, worker: &WorkerConnection, msg: &Message) -> anyhow::Result<()> {
        if self.buffer_until_namespace_known(worker, msg) {
            tracing::debug!(
                worker_id = %worker.id,
                "Buffering registration until the connection namespace is known"
            );
            return Ok(());
        }
        self.dispatch_msg(worker, msg).await
    }

    // WebSocket decoding already owns the message. Preserve that ownership so
    // dispatch can forward request and response JSON without copying it.
    async fn router_msg_owned(
        &self,
        worker: &WorkerConnection,
        msg: Message,
    ) -> anyhow::Result<()> {
        if self.buffer_until_namespace_known(worker, &msg) {
            tracing::debug!(
                worker_id = %worker.id,
                "Buffering registration until the connection namespace is known"
            );
            return Ok(());
        }
        self.dispatch_msg_taken(worker, Cow::Owned(msg), None).await
    }

    /// Applies `msg` unconditionally. The drain calls this directly to bypass
    /// the buffer check that `router_msg` performs.
    async fn dispatch_msg(&self, worker: &WorkerConnection, msg: &Message) -> anyhow::Result<()> {
        self.dispatch_msg_taken(worker, Cow::Borrowed(msg), None)
            .await
    }

    /// [`FX_CALL`] as the call that it stands for, and every other message as it is.
    async fn dispatch_msg_taken(
        &self,
        worker: &WorkerConnection,
        msg: Cow<'_, Message>,
        socket_admission: Option<&mut Option<FxAdmission>>,
    ) -> anyhow::Result<()> {
        match fx_call::taken_apart(&msg) {
            None => {
                self.dispatch_msg_inner(worker, msg, socket_admission, None)
                    .await
            }
            Some(Ok((call, limits))) => {
                self.dispatch_msg_inner(worker, Cow::Owned(call), socket_admission, Some(limits))
                    .await
            }
            Some(Err(error)) => {
                if let Message::InvokeFunction {
                    invocation_id: Some(invocation_id),
                    function_id,
                    ..
                } = msg.into_owned()
                {
                    let answer = Message::InvocationResult {
                        invocation_id,
                        function_id,
                        result: None,
                        error: Some(error),
                        traceparent: None,
                        baggage: None,
                        matched: None,
                        delivered: false,
                    };
                    self.send_msg(worker, answer).await;
                }
                Ok(())
            }
        }
    }

    async fn dispatch_msg_inner(
        &self,
        worker: &WorkerConnection,
        msg: Cow<'_, Message>,
        socket_admission: Option<&mut Option<FxAdmission>>,
        limits: Option<Vec<Vec<iii_fx_policy::NamedEffectSet>>>,
    ) -> anyhow::Result<()> {
        match msg.as_ref() {
            Message::InvokeFunction {
                invocation_id,
                function_id,
                data,
                traceparent,
                baggage,
                action,
                metadata,
                namespace,
                caller,
                observe_depth,
                activation,
                fx_context,
                publication_id: _, // Only a target's captured registration can stamp a delivery.
            } => {
                // First, so nothing that is looked up later takes it out of the record.
                let attempt = activation.as_ref().and_then(|activation| {
                    self.calls.attempt(Some(&activation.observer_id), None, || {
                        self.recorded_caller(worker, caller.as_deref())
                    })
                });
                // A restricted child is tied to the executor of its parent, not to the
                // target namespace requested by this frame. Never infer it from tracing.
                let inherited = if fx_context.is_none() && worker.fx_bindings.unused() {
                    Ok(None)
                } else {
                    let through_observer = activation.is_some();
                    self.inherited_fx_path(worker, *fx_context, caller.as_deref(), through_observer)
                };
                let inherited = inherited.and_then(|parent| {
                    let path = crate::fx::context::FxPath::with_worker(
                        parent,
                        worker.fx_scope.current.load().as_deref(),
                    );
                    let Some(limits) = &limits else {
                        return Ok(path);
                    };
                    self.asked_fx_path(
                        worker,
                        path,
                        limits,
                        namespace.as_deref(),
                        function_id,
                        data,
                    )
                });
                let fx_path = match inherited {
                    Ok(path) => path,
                    Err(error) => {
                        self.calls.denied(attempt, &error.code);
                        let call = Noted {
                            caller: Some(worker.id),
                            said: caller.as_deref(),
                            namespace: effective_namespace(namespace),
                            function_id,
                            baggage: baggage.as_deref(),
                        };
                        self.fx_graphs.note_call(&call, Some(&error.code));
                        if activation.is_none() {
                            // No mock: the engine refuses the call.
                            self.record_or_mock_call(
                                worker,
                                *invocation_id,
                                function_id,
                                namespace,
                                data,
                                action.as_ref(),
                                caller.as_deref(),
                                false,
                            )
                            .await;
                            // A call that has no row there has the row of its refusal.
                            if let Some(bond) = &worker.fx_seal
                                && self.never_recorded(effective_namespace(namespace), function_id)
                            {
                                self.record_refused_call(
                                    bond,
                                    namespace.as_deref(),
                                    function_id,
                                    caller.as_deref(),
                                    data,
                                );
                            }
                        }
                        if let Some(id) = invocation_id
                            .filter(|_| !matches!(action, Some(crate::protocol::CallAction::Void)))
                        {
                            self.send_msg(
                                worker,
                                Message::InvocationResult {
                                    invocation_id: id,
                                    function_id: function_id.clone(),
                                    result: None,
                                    error: Some(error),
                                    traceparent: None,
                                    baggage: None,
                                    matched: None,
                                    delivered: false,
                                },
                            )
                            .await;
                        }
                        return Ok(());
                    }
                };
                let restricted_void =
                    fx_path.is_some() && matches!(action, Some(crate::protocol::CallAction::Void));
                // A call through an observer (v2 §4.6): checked against the
                // observer and routed to its stored target. It runs as the
                // observer's activations do, under the observing worker's
                // session and with no `_caller_worker_id` stamp (decision
                // 49); the request's `function_id` and namespace are not read
                // (D13).
                if let Some(activation) = activation {
                    let engine = self.clone();
                    let worker = worker.clone();
                    let data = data.clone();
                    // Nobody waits for the answer to a `void` call, or to one
                    // without an id: the engine drops a refusal of it.
                    let answer = (*invocation_id)
                        .filter(|_| !matches!(action, Some(crate::protocol::CallAction::Void)));
                    let call = crate::observer::ObserverCall {
                        invocation_id: *invocation_id,
                        data,
                        caller: caller.clone(),
                        observe_depth: *observe_depth,
                        activation: activation.clone(),
                        traceparent: traceparent.clone(),
                        baggage: baggage.clone(),
                        fire_and_forget: answer.is_none(),
                        attempt,
                    };
                    let function_id = function_id.clone();
                    iii_compose_base::task::spawn(async move {
                        let outcome = engine
                            .observers
                            .observer_call_with_fx(&worker, call, fx_path)
                            .await;
                        if let Some(invocation_id) = answer {
                            let (result, error) = match outcome {
                                Ok(result) => (result, None),
                                Err(error) => (None, Some(error)),
                            };
                            engine
                                .send_msg(
                                    &worker,
                                    Message::InvocationResult {
                                        invocation_id,
                                        function_id,
                                        result,
                                        error,
                                        traceparent: None,
                                        baggage: None,
                                        matched: None,
                                        delivered: false,
                                    },
                                )
                                .await;
                        }
                    });
                    return Ok(());
                }
                tracing::debug!(
                    worker_id = %worker.id,
                    invocation_id = %crate::logging::display_option(invocation_id),
                    function_id = %function_id,
                    namespace = %crate::logging::display_option(namespace),
                    traceparent = %crate::logging::display_option(traceparent),
                    baggage = %crate::logging::display_option(baggage),
                    action = ?action,
                    payload = ?self.loggable(effective_namespace(namespace), function_id, data),
                    "InvokeFunction"
                );

                // The record has the call also when the engine refuses it.
                if self
                    .record_or_mock_call(
                        worker,
                        *invocation_id,
                        function_id,
                        namespace,
                        data,
                        action.as_ref(),
                        caller.as_deref(),
                        fx_path.is_none()
                            && !self
                                .fx_graphs
                                .policy_bearing(effective_namespace(namespace), function_id),
                    )
                    .await
                {
                    return Ok(());
                }

                // A named-but-empty namespace is a mistake, not a request for
                // `default`. Answering the caller beats resolving somewhere
                // they did not ask for: the call would otherwise land in
                // whatever the empty string routes to and look like a miss.
                if crate::protocol::is_blank_namespace(namespace) {
                    if let Some(invocation_id) = invocation_id.as_ref().filter(|_| !restricted_void)
                    {
                        let _ = self
                            .send_msg(
                                worker,
                                Message::InvocationResult {
                                    invocation_id: *invocation_id,
                                    function_id: function_id.clone(),
                                    result: None,
                                    error: Some(invalid_invoke_namespace()),
                                    traceparent: None,
                                    baggage: None,
                                    matched: None,
                                    delivered: false,
                                },
                            )
                            .await;
                    } else {
                        tracing::warn!(
                            worker_id = %worker.id,
                            function_id = %function_id,
                            "InvokeFunction carried an empty namespace; dropped"
                        );
                    }
                    return Ok(());
                }

                if !fx_check::is_fx_check(effective_namespace(namespace), function_id)
                    && let Some(caller_id) =
                        caller.as_deref().and_then(|c| c.function_id.as_deref())
                {
                    self.learn_fx_call(
                        worker,
                        caller_id,
                        effective_namespace(namespace),
                        function_id,
                    );
                }

                if let Some(session) = &worker.session {
                    // Resolve strictly in the requested namespace first: RBAC is
                    // still keyed by function id, but the `Function` it inspects
                    // must be the one this invoke would actually reach. A miss
                    // hands RBAC `None` exactly as before, so a forbidden id that
                    // does not exist still answers FORBIDDEN rather than leaking
                    // its absence.
                    if let Err(refused) = self.check_invoke_permission(
                        session,
                        namespace.as_deref(),
                        function_id,
                        data,
                        matches!(action, Some(crate::protocol::CallAction::Enqueue { .. })),
                    ) {
                        if let Some(bond) = &session.fx_seal {
                            self.log_sealed_refusal(
                                bond,
                                worker.id,
                                refused.namespace,
                                refused.function_id,
                                "call",
                            );
                            self.record_refused_call(
                                bond,
                                refused.namespace,
                                refused.function_id,
                                caller.as_deref(),
                                refused.data,
                            );
                        }
                        let error = refused.error;
                        if restricted_void {
                            return Ok(());
                        }
                        let inv_id = (*invocation_id).unwrap_or_else(Uuid::new_v4);
                        self.send_msg(
                            worker,
                            Message::InvocationResult {
                                invocation_id: inv_id,
                                function_id: function_id.clone(),
                                result: None,
                                error: Some(error),
                                traceparent: traceparent.clone(),
                                baggage: baggage.clone(),
                                matched: None,
                                delivered: false,
                            },
                        )
                        .await;
                        return Ok(());
                    }

                    // The namespace a connection declares is an authorization
                    // decision, not a preference. Once the auth function scopes
                    // a session to a set of namespaces, registering outside them
                    // is refused here — before the lease is claimed, so nothing
                    // has to be undone. An unscoped session (empty map) declares
                    // freely, which is every deployment that has not adopted
                    // scoped grants.
                    if function_id == "engine::workers::register" && !session.namespaces.is_empty()
                    {
                        let declared = data
                            .get("namespace")
                            .and_then(|v| v.as_str())
                            .unwrap_or(crate::protocol::DEFAULT_NAMESPACE);
                        if !session.namespaces.contains_key(declared) {
                            let mut permitted: Vec<&str> =
                                session.namespaces.keys().map(String::as_str).collect();
                            permitted.sort_unstable();
                            // A caller that awaits the call still gets its error.
                            if let Some(inv_id) = invocation_id.filter(|_| !restricted_void) {
                                self.send_msg(
                                    worker,
                                    Message::InvocationResult {
                                        invocation_id: inv_id,
                                        function_id: function_id.clone(),
                                        result: None,
                                        error: Some(ErrorBody::new(
                                            crate::protocol::FORBIDDEN,
                                            format!(
                                                "namespace '{}' not allowed for this session \
                                                 (permitted: {})",
                                                declared,
                                                permitted.join(", ")
                                            ),
                                        )),
                                        traceparent: traceparent.clone(),
                                        baggage: baggage.clone(),
                                        matched: None,
                                        delivered: false,
                                    },
                                )
                                .await;
                            }
                            // SDKs register fire-and-forget, so the refusal must
                            // also end the connection: otherwise the worker keeps
                            // running, and registering, in `default`. Drop what it
                            // buffered and anything it sends next first, so a peer
                            // that never acknowledges the Close can't have the grace
                            // timer drain its registrations into `default`.
                            self.cancel_namespace_grace_timer(&worker.id);
                            self.abort_namespace_resolution(worker);
                            self.send_msg(
                                worker,
                                Message::RegistrationRejected {
                                    code: NAMESPACE_FORBIDDEN.to_string(),
                                    namespace: declared.to_string(),
                                    worker_name: data
                                        .get("name")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_string),
                                    function_id: None,
                                    publication_id: None,
                                    owner_worker_id: String::new(),
                                },
                            )
                            .await;
                            let _ = worker
                                .channel
                                .send(Outbound::Raw(WsMessage::Close(None)))
                                .await;
                            return Ok(());
                        }
                    }

                    // Bypass middleware for the engine's own `engine::*` builtins
                    // (introspection, logging, queue ops). Proxying those through
                    // the operator's middleware re-invokes them from the middleware
                    // worker's connection, discarding the caller's RBAC session so
                    // a filtered surface like `engine::functions::list` leaks every
                    // function. A worker-registered `engine::foo` still owns a
                    // `function_owners` entry, so it does NOT bypass — the operator's
                    // middleware keeps intercepting user code.
                    //
                    // A call of a private function from the connection that hosts
                    // it bypasses middleware too (v2 §6): only its host may call it,
                    // so the middleware's forward, made from another connection,
                    // would be refused with FORBIDDEN, and the call goes back to the
                    // worker that made it, as a local call would.
                    if let Some(middleware_id) = self.invoke_middleware(
                        session,
                        effective_namespace(namespace),
                        function_id,
                        worker.id,
                    ) {
                        // This forwarding path cannot carry a restricted continuation.
                        if fx_path.is_some() {
                            if let Some(id) = invocation_id.filter(|_| {
                                !matches!(action, Some(crate::protocol::CallAction::Void))
                            }) {
                                self.send_msg(
                                    worker,
                                    Message::InvocationResult {
                                        invocation_id: id,
                                        function_id: function_id.clone(),
                                        result: None,
                                        error: Some(restricted_middleware_refusal()),
                                        traceparent: None,
                                        baggage: None,
                                        matched: None,
                                        delivered: false,
                                    },
                                )
                                .await;
                            }
                            return Ok(());
                        }
                        let inv_id = (*invocation_id).unwrap_or_else(Uuid::new_v4);
                        // Resolve the middleware in the caller's namespace and hand
                        // it that namespace, so a namespaced invoke reaches the
                        // matching middleware and can re-target the same namespace.
                        let ns = effective_namespace(namespace).to_string();
                        let middleware_input =
                            session.middleware_input(&ns, function_id, data.clone(), action);
                        let engine = self.clone();
                        let w = worker.clone();
                        let middleware_id = middleware_id.to_owned();
                        let function_id = function_id.clone();
                        let traceparent = traceparent.clone();
                        let baggage = baggage.clone();
                        let middleware_metadata = metadata.clone();
                        let cause =
                            self.cause_of_message(Why::Middleware, worker, caller.as_deref());

                        iii_compose_base::task::spawn(async move {
                            let response = match engine
                                .call_value_with_metadata_ns(
                                    cause,
                                    &ns,
                                    &middleware_id,
                                    middleware_input,
                                    middleware_metadata,
                                )
                                .await
                            {
                                Ok(result) => Message::InvocationResult {
                                    invocation_id: inv_id,
                                    function_id,
                                    result,
                                    error: None,
                                    traceparent,
                                    baggage,
                                    matched: None,
                                    delivered: false,
                                },
                                Err(err) => Message::InvocationResult {
                                    invocation_id: inv_id,
                                    function_id,
                                    result: None,
                                    error: Some(err),
                                    traceparent,
                                    baggage,
                                    matched: None,
                                    delivered: false,
                                },
                            };
                            engine.send_msg(&w, response).await;
                        });
                        return Ok(());
                    }
                }

                match action {
                    Some(crate::protocol::CallAction::Enqueue { queue }) => {
                        let ns = effective_namespace(namespace);
                        let message_receipt_id = Uuid::new_v4().to_string();
                        let queued_baggage = crate::telemetry::baggage_with_function_id(
                            baggage.as_deref(),
                            function_id,
                        );
                        let mut enqueue_input = serde_json::json!({
                            "queue": queue,
                            "function_id": function_id,
                            "data": data,
                            "messageReceiptId": message_receipt_id,
                            "traceparent": traceparent,
                            "baggage": queued_baggage,
                        });
                        // The default namespace remains compatible with old
                        // providers. A scoped provider gets the namespace
                        // needed by its consumer.
                        if ns != DEFAULT_NAMESPACE {
                            enqueue_input["namespace"] = Value::from(ns);
                        }
                        // With a path: the provider that was checked and the
                        // context of its call, or that nobody has it. The task
                        // below calls no other one.
                        let mut provider = None;
                        let mut wait = fx_graph::AckWait::default();
                        while fx_path.is_some() || self.fx_graphs.policy_bearing(ns, function_id) {
                            while fx_path.is_some()
                                && let Some(acknowledged) = self.fx_graphs.unacknowledged(
                                    ns,
                                    ENQUEUE_PROVIDER_FUNCTION_ID,
                                    true,
                                    &mut wait,
                                )
                            {
                                acknowledged.await;
                            }
                            let mut found = None;
                            let checked = self
                                .route_check(Some(worker.id), worker.session.as_deref())
                                .job(
                                    ns,
                                    function_id,
                                    fx_path.as_ref(),
                                    fx_graph::RouteInput::Payload(data),
                                )
                                .and_then(|()| {
                                    let Some(path) = &fx_path else {
                                        return Ok(());
                                    };
                                    let handler = match self
                                        .internal_function_handler(ns, ENQUEUE_PROVIDER_FUNCTION_ID)
                                    {
                                        Ok(handler) => handler,
                                        Err(missing) => {
                                            provider = Some(Err(missing));
                                            return Ok(());
                                        }
                                    };
                                    let handler = found.insert(handler);
                                    self.fx_graphs.check_route(
                                        ns,
                                        ENQUEUE_PROVIDER_FUNCTION_ID,
                                        handler,
                                        Some(path),
                                        fx_graph::RouteInput::Payload(&enqueue_input),
                                    )?;
                                    // It does not run under `path`.
                                    let ctx = crate::observer::InvocationCtx::engine_internal()
                                        .with_checked_publication();
                                    provider = Some(Ok((handler.clone(), Some(ctx))));
                                    Ok(())
                                });
                            if let Some(handler) = &found
                                && self.fx_graphs.moved(
                                    ns,
                                    ENQUEUE_PROVIDER_FUNCTION_ID,
                                    true,
                                    handler,
                                    &mut wait,
                                )
                            {
                                continue;
                            }
                            if let Err(error) = checked {
                                let call = Noted {
                                    caller: Some(worker.id),
                                    said: caller.as_deref(),
                                    namespace: ns,
                                    function_id,
                                    baggage: baggage.as_deref(),
                                };
                                self.fx_graphs.note_call(&call, Some(&error.code));
                                if let Some(id) = invocation_id {
                                    self.send_msg(
                                        worker,
                                        Message::InvocationResult {
                                            invocation_id: *id,
                                            function_id: function_id.clone(),
                                            result: None,
                                            error: Some(error),
                                            traceparent: traceparent.clone(),
                                            baggage: baggage.clone(),
                                            matched: None,
                                            delivered: false,
                                        },
                                    )
                                    .await;
                                }
                                return Ok(());
                            }
                            // Only admission is authorized by the current path.
                            // The consumer starts a fresh tree, with no delivery reference.
                            break;
                        }
                        let engine = self.clone();
                        let worker = worker.clone();
                        let invocation_id = *invocation_id;
                        let function_id = function_id.to_string();
                        let queue = queue.to_string();
                        let cause = self.cause_of_message(Why::Enqueue, &worker, caller.as_deref());
                        // Capture the invoke's namespace so the queue provider
                        // enqueues (and the consumer later resolves) the target
                        // in the caller's namespace rather than `default`.
                        let target_namespace = ns.to_string();
                        let traceparent = traceparent.clone();
                        let baggage = baggage.clone();

                        let span = {
                            // Parent context must be on `Context::current()`
                            // BEFORE span creation; `set_parent` after is too
                            // late for `SpanProcessor::on_start`.
                            let parent_cx = crate::telemetry::extract_context(
                                traceparent.as_deref(),
                                baggage.as_deref(),
                            );
                            // The enqueuer's baggage names the enqueuer; rewrite
                            // `iii.function.id` to the function being enqueued so
                            // `BaggageSpanProcessor` stamps this span with the
                            // target, not the caller (the `fn_queue` consumer span
                            // gets the same correction via the stored baggage).
                            let parent_cx = crate::telemetry::with_function_id_baggage(
                                &parent_cx,
                                &function_id,
                            );
                            let _guard = parent_cx.attach();
                            tracing::info_span!(
                                "enqueue_action",
                                otel.name = %format!("enqueue {} → {}", function_id, queue),
                                function_id = %function_id,
                                queue = %queue,
                            )
                        };

                        iii_compose_base::task::spawn(
                            async move {
                                engine
                                    .wait_while_paused(
                                        &target_namespace,
                                        ENQUEUE_PROVIDER_FUNCTION_ID,
                                        Some(worker.id),
                                    )
                                    .await;
                                let has_target_provider = engine
                                    .functions
                                    .get(&target_namespace, ENQUEUE_PROVIDER_FUNCTION_ID)
                                    .is_some();
                                let has_legacy_default_provider = target_namespace
                                    != DEFAULT_NAMESPACE
                                    && engine
                                        .functions
                                        .get(DEFAULT_NAMESPACE, ENQUEUE_PROVIDER_FUNCTION_ID)
                                        .is_some();

                                // A legacy provider in `default` rejects the
                                // additive namespace field. Omitting the field
                                // would enqueue the target function in the
                                // wrong namespace, so fail before invoking it.
                                let result = if !has_target_provider && has_legacy_default_provider
                                {
                                    const CODE: &str = "queue_provider_namespace_unsupported";
                                    engine.calls.denied(cause.attempt, CODE);
                                    Err(ErrorBody::new(
                                        CODE,
                                        format!(
                                            "The queue provider in `{DEFAULT_NAMESPACE}` cannot \
                                             enqueue functions in namespace `{target_namespace}`. \
                                             Update the queue worker to a namespace-aware release \
                                             and register it in `{target_namespace}`."
                                        ),
                                    ))
                                } else {
                                    let provider = provider.unwrap_or_else(|| {
                                        let ns = &target_namespace;
                                        engine
                                            .internal_function_handler(
                                                ns,
                                                ENQUEUE_PROVIDER_FUNCTION_ID,
                                            )
                                            .map(|handler| (handler, None))
                                    });
                                    engine
                                        .call_found_with_metadata_ns(
                                            cause,
                                            &target_namespace,
                                            ENQUEUE_PROVIDER_FUNCTION_ID,
                                            provider,
                                            enqueue_input,
                                            None,
                                        )
                                        .await
                                };

                                if let Some(invocation_id) = invocation_id {
                                    match result {
                                        Ok(_) => {
                                            engine
                                                .send_msg(
                                                    &worker,
                                                    Message::InvocationResult {
                                                        invocation_id,
                                                        function_id: function_id.clone(),
                                                        result: Some(serde_json::json!({
                                                            "messageReceiptId": message_receipt_id
                                                        })),
                                                        error: None,
                                                        traceparent: traceparent.clone(),
                                                        baggage: baggage.clone(),
                                                        matched: None,
                                                        delivered: false,
                                                    },
                                                )
                                                .await;
                                        }
                                        Err(err) => {
                                            // DX: a `function_not_found` on the
                                            // provider means no queue worker is
                                            // installed. Turn the bare error into
                                            // an actionable fix instead of leaking
                                            // the internal provider id alone.
                                            let message = if err.code == "function_not_found" {
                                                format!(
                                                    "No queue provider is installed. \
                                                     `CallAction::Enqueue` routes through the \
                                                     `{}` provider, which the standalone queue \
                                                     worker registers. Add it with \
                                                     `iii call -n <compose-daemon-namespace> \
                                                     compose::add worker=queue`. \
                                                     (underlying: {})",
                                                    ENQUEUE_PROVIDER_FUNCTION_ID, err.message
                                                )
                                            } else {
                                                err.to_string()
                                            };
                                            engine
                                                .send_msg(
                                                    &worker,
                                                    Message::InvocationResult {
                                                        invocation_id,
                                                        function_id: function_id.clone(),
                                                        result: None,
                                                        error: Some(ErrorBody {
                                                            details: err.details,
                                                            ..ErrorBody::new(
                                                                "enqueue_error",
                                                                message,
                                                            )
                                                        }),
                                                        traceparent: traceparent.clone(),
                                                        baggage: baggage.clone(),
                                                        matched: None,
                                                        delivered: false,
                                                    },
                                                )
                                                .await;
                                        }
                                    }
                                }
                            }
                            .instrument(span),
                        );

                        Ok(())
                    }

                    Some(crate::protocol::CallAction::Void) | None => {
                        // A limited SDK can send its first call immediately. Do not
                        // dispatch subsequent frames until its limit is installed.
                        let effect_set_announcement = function_id == "engine::workers::register"
                            && data
                                .get("fx")
                                .is_some_and(|fx| fx.get("allowed_effects").is_some())
                            && self.is_engine_owned_builtin(
                                effective_namespace(namespace),
                                function_id,
                            );
                        // Void never sends a result, even if the caller supplied an ID.
                        let invocation_id = if action.is_none() {
                            *invocation_id
                        } else {
                            None
                        };
                        let Message::InvokeFunction {
                            function_id,
                            namespace,
                            data,
                            traceparent,
                            baggage,
                            metadata,
                            caller,
                            observe_depth,
                            ..
                        } = msg.into_owned()
                        else {
                            unreachable!("matched InvokeFunction above");
                        };
                        // Subscribe before spawning: publication can happen before
                        // the socket first polls its admission future.
                        let installed = effect_set_announcement
                            .then(|| worker.fx_scope.installed.clone().notified_owned());
                        let task = self.spawn_invoke_function(
                            worker,
                            function_id,
                            namespace,
                            data,
                            traceparent,
                            baggage,
                            invocation_id,
                            metadata,
                            caller,
                            observe_depth,
                            fx_path,
                        );
                        if let Some(installed) = installed {
                            let admission = async move {
                                // The rest of registration may replay observers or run hooks
                                // that need the socket to dispatch replies. Wait for scope
                                // publication, not for the whole registration task.
                                tokio::select! {
                                    biased;
                                    _ = installed => Ok(()),
                                    result = task => {
                                        result?;
                                        anyhow::bail!("FX worker announcement did not install its limit");
                                    }
                                }
                            };
                            if let Some(slot) = socket_admission {
                                *slot = Some(Box::pin(admission));
                            } else if let Err(error) = admission.await {
                                self.abort_namespace_resolution(worker);
                                return Err(error);
                            }
                        }
                        Ok(())
                    }
                }
            }
            Message::InvocationResult {
                invocation_id,
                result,
                error,
                traceparent: _,
                baggage: _,
                matched,
                delivered,
                ..
            } => {
                // Keep validation and local removal together: this connection may
                // also be the caller and need its index for disconnect cleanup.
                let pending = {
                    let mut ids = worker.invocations.lock();
                    let mut executions = worker.executions.lock();
                    let running = executions.get(invocation_id).filter(|e| !e.abandoned);
                    let Some(generation) = running.map(|e| e.generation) else {
                        worker.forget_execution(&mut executions, invocation_id);
                        drop(executions);
                        drop(ids);
                        if worker.features.observe_v2()
                            && let Some(set) = self
                                .invocations
                                .observers_for_rejected_reply(worker, invocation_id)
                        {
                            let delivery =
                                crate::observer::RoutedDelivery::of(matched.clone(), *delivered);
                            self.observers.count_rejected_reply(&set, &delivery);
                        }
                        return Ok(());
                    };
                    let Ok(pending) =
                        self.invocations
                            .take_reply(invocation_id, worker.id, generation)
                    else {
                        return Ok(());
                    };
                    executions.remove(invocation_id);
                    if ids.get(invocation_id) == Some(&generation) {
                        ids.remove(invocation_id);
                    }
                    if worker.features.observe_v2() {
                        worker.routed_answers.record(*invocation_id);
                    }
                    worker.forget_inflight_depth(invocation_id);
                    pending
                };

                if let Some(invocation) = pending {
                    // Legacy replies echo a local ID; stamped replies echo the effective ID.
                    // Use neither for payload logging: the pending call already has the exact key.
                    tracing::debug!(
                        function_id = %invocation.function_id,
                        invocation_id = %invocation_id,
                        result = ?self.loggable(&self.connection_namespace(worker), &invocation.function_id, result),
                        error = ?error.as_ref().map(|e| self.loggable(&self.connection_namespace(worker), &invocation.function_id, e)),
                        matched = ?matched.as_ref().map(Vec::len),
                        delivered,
                        "InvocationResult"
                    );
                    let Message::InvocationResult {
                        result,
                        error,
                        matched,
                        delivered,
                        ..
                    } = msg.into_owned()
                    else {
                        unreachable!("matched InvocationResult above");
                    };
                    // An `observe.v2` host's answer says how the call is
                    // delivered (v2 §8.2, decision 55): to the observers the
                    // engine's evaluation selects, among all of them or among
                    // those the function's match hook matched, or by the
                    // function's deliver hook. Read from no other connection,
                    // and never forwarded to the caller.
                    let delivered =
                        worker
                            .features
                            .observe_v2()
                            .then(|| crate::observer::HostDelivery {
                                host: worker.id,
                                delivery: crate::observer::RoutedDelivery::of(matched, delivered),
                            });
                    let result = match error {
                        Some(err) => Err(err),
                        None => Ok(result),
                    };
                    invocation.complete(crate::invocation::Completion { result, delivered });
                    return Ok(());
                } else {
                    // Expected when the caller disconnected before the
                    // executor finished (client-side call timeout,
                    // Ctrl-C, etc). `cleanup_worker` already halted the
                    // invocation, so the late result has nowhere to go.
                    // Logged at debug: it is a normal condition, and a
                    // slow call such as sandbox::exec meets it routinely.
                    tracing::debug!(
                        invocation_id = %invocation_id,
                        "Did not find caller for invocation (caller already disconnected)"
                    );
                }
                Ok(())
            }
            Message::UnregisterFunction { id } => {
                tracing::debug!(
                    function_id = %id,
                    "UnregisterFunction"
                );

                worker.registered().set(id, None);
                let resolved_id = resolve_registration_id(worker, id);
                // Resolved once: every removal below must target the same
                // namespace the registration was written to, and re-reading it
                // per call site invites the two halves to drift apart.
                let namespace = self.connection_namespace(worker);
                let request = PublicationRequest::new(
                    &self.publication_gates,
                    (namespace.clone(), resolved_id.clone()),
                );
                let regular_ids = worker.function_ids.write().await;
                let external_ids = worker.external_function_ids.write().await;
                let committed = request.gate.committed.lock().await;
                fx_graph::defer_refresh(|| {
                    let (mut committed, mut external_ids, mut regular_ids) =
                        (committed, external_ids, regular_ids);
                    let _mutation = request.gate.mutation.lock().unwrap();
                    if external_ids.remove(&resolved_id) {
                        // Only tear down the engine-global registration if this
                        // worker is still the recorded owner, checked and removed
                        // under the owner entry's lock, then released: a fresher
                        // worker that took the id over keeps its http_module and
                        // service_registry entries and its observe descriptor —
                        // the same bug shape `cleanup_worker` guards against.
                        let http_module = self
                            .service_registry
                            .get_service::<HttpFunctionsWorker>("http_functions");
                        if !self.remove_external_function_if_owner(
                            &worker.id,
                            &namespace,
                            &resolved_id,
                            http_module.as_deref(),
                        ) {
                            tracing::debug!(
                                worker_id = %worker.id,
                                function_id = %id,
                                "Skipping external UnregisterFunction — owner changed"
                            );
                            return Ok(());
                        }
                        if http_module.is_some() {
                            self.service_registry
                                .remove_function_from_services(&namespace, &resolved_id);
                        }
                        self.release_external_function_if_owner(
                            &worker.id,
                            &namespace,
                            &resolved_id,
                        );
                        *committed = (*committed).max(request.sequence);
                        tracing::debug!(
                            worker_id = %worker.id,
                            function_id = %id,
                            "Unregistered external function"
                        );
                    } else {
                        regular_ids.remove(&resolved_id);
                        // Same ownership gate as the external branch above.
                        if !self.release_function_if_owner(&worker.id, &namespace, &resolved_id) {
                            tracing::debug!(
                                worker_id = %worker.id,
                                function_id = %id,
                                "Skipping UnregisterFunction — owner changed"
                            );
                        } else {
                            *committed = (*committed).max(request.sequence);
                        }
                    }

                    Ok(())
                })
            }
            Message::RegisterFunction {
                id,
                description,
                request_format: req,
                response_format: res,
                metadata,
                invocation,
                args_format,
                private,
                observable,
                observe,
                effects,
                publication_id,
            } => {
                tracing::debug!(
                    worker_id = %worker.id,
                    function_id = %id,
                    description = ?description,
                    "RegisterFunction"
                );

                // Freeze negotiation for this attempt. A later declaration cannot
                // retroactively attach an ID to a legacy publication.
                let publication_id = publication_id.filter(|_| worker.features.fx_publication_v1());
                let namespace = self.connection_namespace(worker);
                let submitted_key = resolve_registration_id(worker, id);
                let request = PublicationRequest::new(
                    &self.publication_gates,
                    (namespace.clone(), submitted_key.clone()),
                );
                let bytes = json_size(&(id, description, req, res, metadata, args_format, effects));
                let (had, (functions, bytes)) = {
                    let mut registered = worker.registered();
                    (registered.set(id, Some(bytes)), registered.amount())
                };
                if let Err(refused) =
                    self.identities
                        .check_amount(&self.standing_of(&worker.id), functions, bytes)
                {
                    worker.registered().set(id, had);
                    worker.note_refused(id, None);
                    tracing::warn!(worker_id = %worker.id, function_id = %id, reason = %refused.message, "refusing a registration");
                    self.reject_publication_attempt(
                        worker,
                        &namespace,
                        &submitted_key,
                        publication_id,
                        &refused.code,
                    )
                    .await;
                    return Ok(());
                }
                let mut reg_id = id.clone();
                let mut reg_description = description.clone();
                let mut reg_metadata = metadata.clone();
                // A 0.25 SDK says `observable: false` as `observe.allow: false`.
                let mut options = crate::observer::FunctionOptions {
                    args_format: args_format.clone(),
                    private: *private,
                    observable: *observable
                        && observe.as_ref().is_none_or(|descriptor| descriptor.allow()),
                };

                if let Some(session) = &worker.session {
                    if !session.allow_function_registration {
                        tracing::warn!(
                            worker_id = %worker.id,
                            function_id = %id,
                            "function registration not allowed for this session"
                        );
                        self.reject_publication_attempt(
                            worker,
                            &namespace,
                            &submitted_key,
                            publication_id,
                            crate::protocol::FORBIDDEN,
                        )
                        .await;
                        return Ok(());
                    }

                    if let Some(hook_fn_id) = session
                        .config
                        .rbac
                        .as_ref()
                        .and_then(|c| c.on_function_registration_function_id.as_ref())
                    {
                        let mut hook_input = serde_json::json!({
                            "function_id": id,
                            "description": description,
                            "metadata": metadata,
                            // The namespace this function registers in (RegisterFunction
                            // is buffered until the connection namespace resolves, so
                            // this is the real one), letting the hook authorize per
                            // namespace since the same id can exist in several.
                            "namespace": namespace,
                            "private": options.private,
                            "observable": options.observable,
                            "context": session.context,
                        });
                        if let Some(schema) = &options.args_format {
                            hook_input["args_format"] = schema.clone();
                        }
                        match self
                            .call_value_with_metadata_ns(
                                self.cause_of_message(Why::RegisterHook, worker, None),
                                DEFAULT_NAMESPACE,
                                hook_fn_id,
                                hook_input,
                                None,
                            )
                            .await
                        {
                            Ok(Some(v)) if v.is_object() => {
                                if let Some(s) = v.get("function_id").and_then(|v| v.as_str()) {
                                    reg_id = s.to_string();
                                }
                                if let Some(s) = v.get("description").and_then(|v| v.as_str()) {
                                    reg_description = Some(s.to_string());
                                }
                                if let Some(m) = v.get("metadata").cloned() {
                                    reg_metadata = Some(m);
                                }
                                if let Some(b) = v.get("private").and_then(|v| v.as_bool()) {
                                    options.private = b;
                                }
                                if let Some(b) = v.get("observable").and_then(|v| v.as_bool()) {
                                    options.observable = b;
                                }
                                if let Some(schema) = v.get("args_format") {
                                    options.args_format =
                                        (!schema.is_null()).then(|| schema.clone());
                                }
                            }
                            other => {
                                tracing::warn!(
                                    worker_id = %worker.id,
                                    function_id = %id,
                                    result = ?other,
                                    "function registration denied by hook"
                                );
                                self.reject_publication_attempt(
                                    worker,
                                    &namespace,
                                    &submitted_key,
                                    publication_id,
                                    crate::protocol::FORBIDDEN,
                                )
                                .await;
                                return Ok(());
                            }
                        }
                    }
                }

                reg_id = resolve_registration_id(worker, &reg_id);

                // `engine::*` is reserved for engine/builtin infrastructure, which
                // lives in `default`. Refuse a worker registering an `engine::*`
                // id in any other namespace: otherwise it would inherit the
                // infrastructure RBAC carve-out AND the `engine::*` middleware
                // bypass (both keyed by bare id) that are meant only for the real
                // builtins. In `default` the claim below refuses an id the engine
                // hosts (`claim_in`), and `ENGINE_RESERVED_PREFIXES` reserves the
                // whole prefixes the engine serves, hosted ids or not; outside
                // `default` there is nothing to conflict with, so reserve
                // `engine::*` here.
                let engine_id =
                    reg_id.starts_with("engine::") && !is_namespace_scoped_queue_function(&reg_id);
                let reserved_engine_id = engine_id && namespace != DEFAULT_NAMESPACE;
                let reserved_builtin_prefix = namespace == DEFAULT_NAMESPACE
                    && ENGINE_RESERVED_PREFIXES
                        .iter()
                        .any(|p| reg_id.starts_with(p));
                let reserved = reserved_engine_id || reserved_builtin_prefix;

                // iii fx: a sealed guest registers only plain functions of its own code. An
                // HTTP function would run from the host, outside the seal, and an id of the
                // operator plane would answer a call that Compose or the engine makes.
                if let Some(bond) = &worker.fx_seal
                    && (bond.check || !reserved)
                    && (invocation.is_some()
                        // The check takes the calls of such an id for calls of the engine's own.
                        || (bond.check && engine_id)
                        || !crate::fx::seal::sealed_may_register(&reg_id)
                        || self.check_holds(bond, &namespace, &reg_id))
                {
                    self.record_refusal(
                        bond,
                        crate::fx::seal::check::Refusal {
                            action: if invocation.is_some() {
                                calls_record::RefusedAction::RegisterHttp
                            } else {
                                calls_record::RefusedAction::Register
                            },
                            namespace: Some(&namespace),
                            function_id: &reg_id,
                            by: None,
                            id: None,
                        },
                    );
                    tracing::warn!(
                        worker_id = %worker.id,
                        function_id = %reg_id,
                        "refusing a registration that a sealed worker may not make"
                    );
                    let refusal = |code: &str, owner: &str| Message::RegistrationRejected {
                        code: code.to_string(),
                        namespace: namespace.clone(),
                        worker_name: None,
                        function_id: Some(reg_id.clone()),
                        publication_id,
                        owner_worker_id: owner.to_string(),
                    };
                    if bond.check {
                        // The one code that no released SDK stops at: the check still sees the
                        // other functions of the worker. The refusal is in the record already.
                        let msg = refusal(
                            FUNCTION_NAMESPACE_CONFLICT,
                            "engine (not open in fx::check)",
                        );
                        let _ = worker.channel.send(Outbound::Protocol(msg)).await;
                    } else {
                        self.send_msg(worker, refusal(crate::protocol::FORBIDDEN, ""))
                            .await;
                    }
                    return Ok(());
                }

                if reserved {
                    if reserved_builtin_prefix {
                        tracing::warn!(
                            worker_id = %worker.id,
                            function_id = %reg_id,
                            "sandbox::* is served by the engine's sandbox router; adapters register <adapter>::*"
                        );
                    } else {
                        tracing::warn!(
                            worker_id = %worker.id,
                            function_id = %reg_id,
                            namespace = %namespace,
                            "refusing a reserved `engine::*` function id outside the `default` namespace"
                        );
                    }
                    // Tell the worker (non-fatal, same shape as the conflict path):
                    // otherwise it believes the registration succeeded and only
                    // learns otherwise when invocations return function_not_found.
                    self.send_msg(
                        worker,
                        Message::RegistrationRejected {
                            code: FUNCTION_NAMESPACE_CONFLICT.to_string(),
                            namespace: namespace.clone(),
                            worker_name: None,
                            function_id: Some(reg_id.clone()),
                            publication_id,
                            // Reserved-prefix refusal, not a real conflict: the
                            // engine owns it, and the SDKs print this field as the
                            // owner ("already exported by worker <owner>").
                            owner_worker_id: "engine (reserved prefix)".to_string(),
                        },
                    )
                    .await;
                    return Ok(());
                }

                // Options the engine cannot honour refuse this one
                // registration, before anything is claimed: a 0.25 `observe`
                // object asking for a delivery other than `auto`, and an
                // `args_format` that is not a JSON Schema.
                let refusal = if observe
                    .as_ref()
                    .is_some_and(|descriptor| !descriptor.is_supported())
                {
                    Some((
                        crate::protocol::observe_codes::UNSUPPORTED,
                        "`observe.delivery` other than `auto`: this engine delivers every \
                         function's calls one way; register the function with \
                         `args_format` and `private` instead"
                            .to_string(),
                    ))
                } else {
                    options.args_format.as_ref().and_then(|schema| {
                        crate::observer::validate_args_format(schema)
                            .err()
                            .map(|reason| {
                                (crate::protocol::observe_codes::INVALID_ARGS_FORMAT, reason)
                            })
                    })
                };
                if let Some((code, reason)) = refusal {
                    tracing::warn!(
                        worker_id = %worker.id,
                        function_id = %reg_id,
                        code = %code,
                        reason = %reason,
                        "refusing a registration"
                    );
                    self.send_msg(
                        worker,
                        Message::RegistrationRejected {
                            code: code.to_string(),
                            namespace: namespace.clone(),
                            worker_name: None,
                            function_id: Some(reg_id.clone()),
                            publication_id,
                            owner_worker_id: String::new(),
                        },
                    )
                    .await;
                    return Ok(());
                }

                let policy = crate::fx::function_policy::ReferencePlan::of_registration(
                    &reg_id,
                    req.as_ref(),
                )
                .and_then(|policy| {
                    if policy.is_some() && invocation.is_some() {
                        Err("HTTP invocation registrations cannot carry function policy")
                    } else {
                        Ok(policy.map(Arc::new))
                    }
                });
                let policy = match policy {
                    Ok(policy) => policy,
                    Err(reason) => {
                        tracing::warn!(worker_id = %worker.id, function_id = %reg_id, %reason,
                            "refusing invalid function policy");
                        self.send_msg(
                            worker,
                            Message::RegistrationRejected {
                                code: "INVALID_FUNCTION_POLICY".into(),
                                namespace: namespace.clone(),
                                worker_name: None,
                                function_id: Some(reg_id.clone()),
                                publication_id,
                                owner_worker_id: String::new(),
                            },
                        )
                        .await;
                        return Ok(());
                    }
                };
                let request = if submitted_key == reg_id {
                    request
                } else {
                    PublicationRequest::new(
                        &self.publication_gates,
                        (namespace.clone(), reg_id.clone()),
                    )
                };
                let prepared = if let Some(invocation) = invocation {
                    // Refuse conflicts before resolving a URL or reading auth material.
                    // This is a dry run; only the post-validation claim takes a lease.
                    if let Err(conflict) = self.check_or_claim_in(
                        &namespace,
                        worker.id,
                        &reg_id,
                        InvocationKind::External,
                        false,
                    ) {
                        self.reject_function_claim(worker, conflict, publication_id)
                            .await;
                        return Ok(());
                    }
                    let Some(module) = self
                        .service_registry
                        .get_service::<HttpFunctionsWorker>("http_functions")
                    else {
                        tracing::error!(worker_id = %worker.id, function_id = %reg_id, "HTTP functions module not loaded");
                        self.reject_publication_attempt(
                            worker,
                            &namespace,
                            &reg_id,
                            publication_id,
                            "HTTP_FUNCTIONS_UNAVAILABLE",
                        )
                        .await;
                        return Ok(());
                    };
                    let config = HttpFunctionConfig {
                        function_path: reg_id.clone(),
                        url: invocation.url.clone(),
                        method: invocation.method.clone(),
                        timeout_ms: invocation.timeout_ms,
                        headers: invocation.headers.clone(),
                        auth: invocation.auth.clone(),
                        description: reg_description.clone(),
                        request_format: req.clone(),
                        response_format: res.clone(),
                        metadata: reg_metadata.clone(),
                        registered_at: Some(Timestamp::now()),
                        updated_at: None,
                    };
                    module.warn_deprecated_registration(worker.id);
                    let auth = match module.prepare_http_function(&config).await {
                        Ok(auth) => auth,
                        Err(err) => {
                            tracing::error!(worker_id = %worker.id, function_id = %reg_id, error = ?err, "Failed to register HTTP invocation function");
                            self.reject_publication_attempt(
                                worker,
                                &namespace,
                                &reg_id,
                                publication_id,
                                &err.code,
                            )
                            .await;
                            return Ok(());
                        }
                    };
                    #[cfg(test)]
                    if let Some((id, resume)) = &self.pause_prepared_http
                        && *id == worker.id
                    {
                        resume.notified().await;
                    }
                    Some((module, config, auth))
                } else {
                    None
                };

                let regular_ids = worker.function_ids.write().await;
                let external_ids = worker.external_function_ids.write().await;
                let publication_guard = request.gate.committed.lock().await;
                if *publication_guard > request.sequence {
                    drop((publication_guard, regular_ids, external_ids));
                    self.reject_publication_attempt(
                        worker,
                        &namespace,
                        &reg_id,
                        publication_id,
                        "REGISTRATION_SUPERSEDED",
                    )
                    .await;
                    return Ok(());
                }
                if worker
                    .cleanup_claimed
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Ok(());
                }
                // Claim ownership BEFORE mutating any engine-global state. An
                // old worker's `cleanup_worker` running on another task can
                // see the pre-claim `function_owners` entry, match its own
                // id, and tear down the registration we're about to write.
                // Claiming first makes the CAS release in cleanup see the new
                // owner and bail out for every subsequent step.
                //
                // It is also the gate: a rejected claim must leave every
                // registry untouched, so nothing below this point runs.
                let claim = || {
                    if invocation.is_some() {
                        self.claim_external_function(&namespace, worker.id, &reg_id)
                    } else {
                        self.claim_function(&namespace, worker.id, &reg_id)
                    }
                };
                #[cfg(test)]
                if let Some((id, resume)) = &self.pause_after_claim
                    && *id == worker.id
                {
                    {
                        let _mutation = request.gate.mutation.lock().unwrap();
                        claim().expect("pause hook requires a successful claim");
                    }
                    resume.notified().await;
                    // A synchronous takeover may have revoked this provisional claim
                    // and already notified the worker while the hook was suspended.
                    if !self
                        .function_owners
                        .get(&request.key)
                        .is_some_and(|owner| owner.0 == worker.id)
                    {
                        drop((publication_guard, regular_ids, external_ids));
                        self.reject_publication_attempt(
                            worker,
                            &namespace,
                            &reg_id,
                            publication_id,
                            FUNCTION_NAMESPACE_CONFLICT,
                        )
                        .await;
                        return Ok(());
                    }
                }
                let mut replaced = None;
                let result = fx_graph::defer_refresh(|| {
                    let (mut publication_guard, mut external_ids, mut regular_ids) =
                        (publication_guard, external_ids, regular_ids);
                    let _mutation = request.gate.mutation.lock().unwrap();
                    claim()?;
                    worker.note_refused(&reg_id, None);

                    self.service_registry
                        .register_service_from_function_id(&namespace, &reg_id);

                    // Before the function lands in the registry: the observers
                    // that registration activates must see these options. A function
                    // that anyone may call opens after it.
                    let opens = !options.private;
                    self.observers
                        .announce_options(&namespace, &reg_id, options);

                    // Parse once for both invocation kinds. Bad effects make the
                    // function unknown, not a failed registration.
                    let effects = effects.as_ref().and_then(|value| {
                        crate::fx::FunctionEffects::parse(value)
                        .inspect_err(|reason| {
                            tracing::warn!(worker_id = %worker.id, function_id = %reg_id, %reason,
                                "fx: malformed `effects`; the function registers as unknown");
                        })
                        .ok()
                        .map(Arc::new)
                    });
                    let policy_bearing = policy.is_some();
                    if policy_bearing {
                        self.fx_graphs.enable_policy();
                    }
                    let publication = fx_graph::WorkerPublication {
                        policy,
                        publication_id,
                        owner: worker.id,
                        namespace: namespace.clone(),
                        function_id: reg_id.clone(),
                        kind: if invocation.is_some() {
                            InvocationKind::External
                        } else {
                            InvocationKind::Regular
                        },
                        effects: effects.clone(),
                    };

                    // This is the accepted publication, not a provisional claim.
                    // Update under the same mutation lock as revocation and catch-up.
                    let receipt = publication_id
                        .map(|id| PublicationReceipt::new(worker, id, policy_bearing));
                    replaced = match &receipt {
                        Some(receipt) => self
                            .publication_ids
                            .insert(request.key.clone(), receipt.clone()),
                        None => self
                            .publication_ids
                            .remove(&request.key)
                            .map(|(_, replaced)| replaced),
                    };
                    *publication_guard = request.sequence;
                    if let Some((module, config, auth)) = prepared {
                        fx_graph::PUBLICATION.sync_scope(publication, || {
                            module.publish_http_function(&namespace, config, auth)
                        });
                        if opens {
                            self.observers.open_callers(&namespace, &reg_id);
                        }
                        regular_ids.remove(&reg_id);
                        external_ids.insert(reg_id.clone());
                        self.record_registration(worker, &namespace, &reg_id);
                        return Ok(());
                    }
                    external_ids.remove(&reg_id);
                    if let Some(module) = self
                        .service_registry
                        .get_service::<HttpFunctionsWorker>("http_functions")
                    {
                        module.http_functions().remove(&request.key);
                    }

                    // Must match the namespace used for the service above, and the
                    // one the unregister/cleanup paths resolve from the connection.
                    fx_graph::PUBLICATION.sync_scope(publication, || {
                        self.register_function_with_receipt(
                            &namespace,
                            RegisterFunctionRequest {
                                function_id: reg_id.clone(),
                                description: reg_description,
                                request_format: req.clone(),
                                response_format: res.clone(),
                                metadata: reg_metadata,
                            },
                            worker.published_handler(publication_id, policy_bearing),
                            effects,
                            receipt.clone(),
                        )
                    });
                    if opens {
                        self.observers.open_callers(&namespace, &reg_id);
                    }

                    regular_ids.insert(reg_id.clone());
                    self.record_registration(worker, &namespace, &reg_id);
                    // The success ack an `observe.v1` owner gets, with the
                    // function's observers (protocol.md §2.3).
                    self.observers.announce_registration(
                        self,
                        worker,
                        &namespace,
                        &reg_id,
                        receipt.as_deref(),
                    );
                    // Writerless peers consume the in-process notification, not a
                    // WebSocket batch. Do not wait for a writer that does not exist.
                    if worker.writer.get().is_none()
                        && let Some(receipt) = receipt
                    {
                        receipt.open();
                    }
                    Ok(())
                });
                // Now that the new handler is there for the calls that this wakes.
                if let Some(replaced) = replaced {
                    replaced.retire();
                }
                if let Err(conflict) = result {
                    self.reject_function_claim(worker, conflict, publication_id)
                        .await;
                }
                Ok(())
            }
            Message::RegisterService {
                id,
                name,
                description,
                parent_service_id,
            } => {
                let effective_name = if name.is_empty() { &id } else { &name };
                tracing::debug!(
                    service_id = %id,
                    service_name = %effective_name,
                    description = ?description,
                    parent_service_id = ?parent_service_id,
                    "RegisterService"
                );
                let services = self
                    .service_registry
                    .services
                    .iter()
                    .map(|entry| entry.key().clone())
                    .collect::<Vec<_>>();
                tracing::debug!(services = ?services, "Current services");

                self.service_registry.insert_service(
                    &self.connection_namespace(worker),
                    Service::with_parent(
                        effective_name.to_string(),
                        id.clone(),
                        parent_service_id.clone(),
                    ),
                );

                Ok(())
            }
            Message::Reattach {
                previous_worker_id,
                reattach_token,
            } => {
                // First message of a reconnect replay: the worker presents
                // the identity of its previous connection so the engine can
                // retire it before processing the replayed registrations
                // that follow on this sequential read loop — they must land
                // on a clean slate instead of racing the old connection's
                // cleanup (the reconnect ownership kill loop).
                // Without an upgrade declaration this can also be a call-only
                // client. Leave ordinary calls alone, but never transfer a live
                // connection to a session that cannot announce a worker.
                if worker.handshake_namespace.is_none()
                    && let Some(session) = &worker.session
                    && let Some(rejected) = self.admission_rejection(session, None)
                {
                    if Uuid::parse_str(previous_worker_id)
                        .ok()
                        .and_then(|id| self.worker_registry.get_worker(&id))
                        .is_none()
                    {
                        // No live worker to protect. Do not restore observers or leases.
                        return Ok(());
                    }
                    self.cancel_namespace_grace_timer(&worker.id);
                    self.abort_namespace_resolution(worker);
                    self.send_msg(worker, rejected).await;
                    let _ = worker
                        .channel
                        .send(Outbound::Raw(WsMessage::Close(None)))
                        .await;
                    return Ok(());
                }
                let Ok(prev) = Uuid::parse_str(previous_worker_id) else {
                    tracing::warn!(
                        worker_id = %worker.id,
                        previous_worker_id = %previous_worker_id,
                        "Reattach with malformed previous worker id; ignoring"
                    );
                    return Ok(());
                };
                if prev == worker.id {
                    return Ok(());
                }
                // A replaced worker stays one across its connections. Ids are public, so this
                // is taken on its word: claiming it only costs the claimant its name. Its next
                // connection is one too only when this one had the token.
                if self.was_replaced(&prev) {
                    worker
                        .replaced
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    if self.is_token_of_replaced(&prev, reattach_token.as_deref()) {
                        self.remember_replaced(worker);
                    }
                }
                let Some(old) = self.worker_registry.get_worker(&prev) else {
                    // The previous connection is already torn down; its
                    // observers may still be in their grace period, and the
                    // registry checks the token it kept for them.
                    self.reattach_observers_when_named(worker, prev, reattach_token.clone())
                        .await;
                    return Ok(());
                };
                // Worker ids are public (engine::workers::list,
                // engine::on-workers-changed), so the id alone must never be
                // able to evict a live worker. The token was only ever sent
                // over the previous connection's own socket — presenting it
                // proves this is the same worker reconnecting.
                if reattach_token.as_deref() != Some(old.reattach_token.to_string().as_str()) {
                    tracing::warn!(
                        worker_id = %worker.id,
                        previous_worker = %prev,
                        "Reattach with wrong or missing token; ignoring"
                    );
                    return Ok(());
                }
                // A connection never moves into or out of a sealed run.
                let same_seal = match (&old.fx_seal, &worker.fx_seal) {
                    (None, None) => true,
                    (Some(old), Some(new)) => Arc::ptr_eq(old, new),
                    _ => false,
                };
                if !same_seal {
                    tracing::warn!(
                        worker_id = %worker.id,
                        previous_worker = %prev,
                        "Reattach across a sealed run boundary; ignoring"
                    );
                    return Ok(());
                }
                tracing::info!(
                    new_worker = %worker.id,
                    previous_worker = %prev,
                    "Reattach: retiring previous connection of reconnected worker"
                );
                // The waits below hold this connection's read loop: they are
                // the engine's time, not the peer's silence.
                let _engine_time = worker.activity.pause();
                // The same worker is back: its name moves to this connection
                // before the old one is torn down, so a connection waiting
                // for the name (`worker_name_conflict: wait`) cannot take it
                // in between and refuse the returning owner.
                // It stays with this connection until it registers (which
                // keeps it or lets it go) or goes away.
                // A previous connection with no name yet may hold one an
                // earlier `Reattach` moved to it.
                let key = match self.worker_registry.get_worker_name(&prev) {
                    Some(worker_name) => Some((self.connection_namespace(&old), worker_name)),
                    None => old
                        .moved_lease
                        .lock()
                        .expect("moved lease poisoned")
                        .clone(),
                };
                if let Some(key) = key
                    && let Some(mut owner) = self.worker_name_owners.get_mut(&key)
                    && *owner == prev
                {
                    *owner = worker.id;
                    drop(owner);
                    if let Some(mut handover) = self.handovers.get_mut(&key)
                        && handover.holder == Some(prev)
                    {
                        handover.holder = Some(worker.id);
                    }
                    *worker.moved_lease.lock().expect("moved lease poisoned") = Some(key);
                }
                // Evict FIRST: the old read loop exits at its next poll
                // (biased select checks eviction before draining more
                // frames), discarding any still-buffered stale
                // registrations, and its exit path runs the connection's
                // cleanup. Await that cleanup's COMPLETION — running it here
                // concurrently with a still-draining reader could snapshot
                // before an in-flight registration commits and orphan it.
                old.evict.notify_one();
                let cleaned = if old.has_reader.load(std::sync::atomic::Ordering::SeqCst) {
                    let mut done = old.cleanup_done.subscribe();
                    matches!(
                        tokio::time::timeout(REATTACH_EVICT_TIMEOUT, done.wait_for(|d| *d)).await,
                        Ok(Ok(_))
                    )
                } else {
                    false
                };
                if !cleaned {
                    // No reader on this connection (or it is wedged
                    // mid-message): tear down directly. The ownership guards
                    // in the release paths keep any late stale write from
                    // clobbering the replay that follows.
                    self.cleanup_worker(&old).await;
                }
                drop(_engine_time);
                // The teardown suspended the previous connection's observers;
                // they move to this one, counters intact, before its replayed
                // `observe`s arrive.
                self.reattach_observers_when_named(worker, prev, reattach_token.clone())
                    .await;
                Ok(())
            }
            Message::Ping => {
                self.send_msg(worker, Message::Pong).await;
                Ok(())
            }
            Message::Pong => Ok(()),
            Message::WorkerRegistered { .. } => {
                // This message is sent from engine to worker, not the other way around
                // If we receive it here, just ignore it
                Ok(())
            }
            Message::RegistrationRejected { .. } => {
                // This message is sent from engine to worker, not the other way around
                // If we receive it here, just ignore it
                Ok(())
            }
            // Observe messages from workers (protocol.md §2.2).
            Message::Observe {
                id,
                source,
                target,
                metadata,
                max_fires,
                expires_in_ms,
                max_in_flight,
            } => {
                tracing::debug!(
                    worker_id = %worker.id,
                    observer_id = %id,
                    function_id = %source.function_id,
                    target = %target.function_id,
                    "Observe"
                );
                self.observers
                    .observe(
                        self,
                        worker,
                        crate::observer::ObserveRequest {
                            id: id.clone(),
                            source: (**source).clone(),
                            target: target.clone(),
                            metadata: metadata.clone(),
                            max_fires: *max_fires,
                            expires_in_ms: *expires_in_ms,
                            max_in_flight: *max_in_flight,
                        },
                    )
                    .await;
                Ok(())
            }
            Message::Unobserve { id } => {
                tracing::debug!(worker_id = %worker.id, observer_id = %id, "Unobserve");
                self.observers.unobserve(worker.id, id);
                Ok(())
            }
            Message::ObserverAck {
                function_id,
                namespace,
                id,
                revision,
                error,
            } => {
                tracing::debug!(
                    worker_id = %worker.id,
                    function_id = %function_id,
                    observer_id = %id,
                    revision,
                    rejected = error.is_some(),
                    "ObserverAck"
                );
                self.observers.observer_ack(
                    worker.id,
                    &self.connection_namespace(worker),
                    function_id,
                    namespace.as_deref(),
                    id,
                    *revision,
                    error.clone(),
                );
                Ok(())
            }
            Message::InvocationsObserved { items } => {
                let full = self.observers.report(
                    worker.id,
                    &self.connection_namespace(worker),
                    &worker.routed_answers,
                    items.clone(),
                );
                // Not read from a socket: one hold at most.
                if !full.is_empty() {
                    self.observers
                        .wait_for_room(&mut crate::observer::ReportHold::default(), &full)
                        .await;
                }
                Ok(())
            }
            Message::LocalInvocationStats {
                functions,
                dropped_reports,
                ..
            } => {
                self.observers.local_stats(
                    worker.id,
                    &self.connection_namespace(worker),
                    functions,
                    dropped_reports,
                );
                Ok(())
            }
            // Engine → worker messages. A worker sending one is ignored, like
            // `WorkerRegistered` above.
            Message::ObserveResult { .. }
            | Message::ObserverStateChanged { .. }
            | Message::FunctionRegistered { .. }
            | Message::ObserverAdded { .. }
            | Message::ObserverRemoved { .. } => Ok(()),
        }
    }

    // Callers that already own a JSON value do not need to serialize its tree again.
    /// Each call that the engine itself makes goes through here, and `cause` puts it in the
    /// record. No mock answers it.
    pub(crate) async fn call_value_with_metadata_ns(
        &self,
        cause: Cause,
        namespace: &str,
        function_id: &str,
        input: Value,
        metadata: Option<Arc<Value>>,
    ) -> Result<Option<Value>, ErrorBody> {
        self.wait_while_paused(namespace, function_id, None).await;
        let found = self
            .internal_function_handler(namespace, function_id)
            .map(|handler| (handler, None));
        self.call_found_with_metadata_ns(cause, namespace, function_id, found, input, metadata)
            .await
    }

    /// [`Self::call_value_with_metadata_ns`] of the handler that the caller already found. With a
    /// context, the caller also checked it: it is not checked again.
    async fn call_found_with_metadata_ns(
        &self,
        cause: Cause,
        namespace: &str,
        function_id: &str,
        found: Result<FoundHandler, ErrorBody>,
        input: Value,
        metadata: Option<Arc<Value>>,
    ) -> Result<Option<Value>, ErrorBody> {
        let made = |_: Option<&ErrorBody>| self.record_made(&cause, namespace, function_id);
        let (mut function, checked) = found.inspect_err(|error| made(Some(error)))?;
        let ctx = match checked {
            Some(ctx) => ctx,
            None => {
                let limited = crate::observer::InvocationCtx::current()
                    .is_some_and(|ctx| ctx.needs_publication());
                let mut wait = fx_graph::AckWait::default();
                loop {
                    while let Some(acknowledged) =
                        self.fx_graphs
                            .unacknowledged(namespace, function_id, limited, &mut wait)
                    {
                        acknowledged.await;
                    }
                    let ctx = self
                        .check_internal_call(namespace, function_id, &mut function, &input)
                        .inspect_err(|error| made(Some(error)))?;
                    if !self
                        .fx_graphs
                        .moved(namespace, function_id, limited, &function, &mut wait)
                    {
                        break ctx;
                    }
                }
            }
        };
        self.call_handler_with_metadata(
            namespace,
            function_id.to_owned(),
            (function, ctx),
            input,
            metadata,
            &made,
        )
        .await
    }

    pub(crate) fn function_has_policy(&self, namespace: &str, function_id: &str) -> bool {
        self.fx_graphs.policy_bearing(namespace, function_id)
    }

    fn internal_function_handler(
        &self,
        namespace: &str,
        function_id: &str,
    ) -> Result<Arc<crate::function::HandlerFn>, ErrorBody> {
        self.functions
            .get_handler(namespace, function_id)
            .ok_or_else(|| ErrorBody {
                code: "function_not_found".into(),
                message: Some(function_id)
                    .filter(|id| self.functions.namespaces_for(id).is_empty())
                    .and_then(crate::missing_function_hints::migration_message)
                    .unwrap_or_else(|| {
                        format!(
                            "Function {} not found in namespace {}",
                            function_id, namespace
                        )
                    }),
                stacktrace: None,
                details: None,
            })
    }

    /// The checks of a call that the engine itself makes, and the context of that call.
    fn check_internal_call(
        &self,
        namespace: &str,
        function_id: &str,
        function: &mut Arc<crate::function::HandlerFn>,
        input: &Value,
    ) -> Result<crate::observer::InvocationCtx, ErrorBody> {
        let ctx = crate::observer::InvocationCtx::internal_forward(namespace);
        let check = self.route_check(None, None);
        check.enter(namespace, function_id, function)?;
        let path = ctx.fx_delivery().map(|fx| fx.path());
        if path.is_none() && !self.fx_graphs.has_policy() {
            return Ok(ctx);
        }
        let input = fx_graph::RouteInput::Payload(input);
        let path = check.call_current(namespace, function_id, function, path, input)?;
        Ok(match path {
            Some(path) => ctx.with_fx_path(path, namespace),
            None => ctx,
        })
    }

    fn call_handler_with_metadata<'a>(
        &'a self,
        namespace: &'a str,
        function_id: String,
        (function, invocation_ctx): (
            Arc<crate::function::HandlerFn>,
            crate::observer::InvocationCtx,
        ),
        input: Value,
        metadata: Option<Arc<Value>>,
        routed: crate::invocation::Routed<'a>,
    ) -> impl Future<Output = Result<Option<Value>, ErrorBody>> + Send + 'a {
        // Use the current tracing context to preserve parent-child links.
        let ctx = tracing::Span::current().context();
        let traceparent = inject_traceparent_from_context(&ctx);
        let baggage = inject_baggage_from_context(&ctx);
        let invocation = self.invocations.handle_invocation_with_handler(
            None,
            None,
            function_id,
            namespace,
            input,
            function,
            traceparent,
            baggage,
            None,
            metadata,
            invocation_ctx,
            Some(routed),
        );
        // Adapt the existing future without an extra async frame for its arguments.
        invocation.map(|result| match result {
            Ok(result) => result,
            Err(err) => Err(ErrorBody {
                code: "invocation_error".into(),
                message: err.to_string(),
                stacktrace: None,
                details: None,
            }),
        })
    }

    /// Admission uses the same permission as the subsequent worker announcement,
    /// which invokes the engine builtin in `default`, not in the target namespace.
    fn admission_rejection(&self, session: &Session, namespace: Option<&str>) -> Option<Message> {
        let code = if namespace.is_some_and(|ns| {
            !session.namespaces.is_empty() && !session.namespaces.contains_key(ns)
        }) {
            NAMESPACE_FORBIDDEN
        } else if !self.is_function_allowed(session, None, "engine::workers::register") {
            crate::protocol::FORBIDDEN
        } else {
            return None;
        };
        Some(Message::RegistrationRejected {
            code: code.to_owned(),
            namespace: namespace.unwrap_or(DEFAULT_NAMESPACE).to_owned(),
            worker_name: None,
            function_id: None,
            publication_id: None,
            owner_worker_id: String::new(),
        })
    }

    pub(crate) async fn handle_worker(
        &self,
        socket: WorkerSocket,
        peer: SocketAddr,
        uri: Uri,
        headers: HeaderMap,
        config: Arc<WorkerManagerConfig>,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        tracing::debug!(peer = %peer, "Worker connected via WebSocket");
        let WorkerSocket {
            reader: mut ws_rx,
            writer: mut ws_tx,
        } = socket;
        // A peer that stopped reading (frozen process, lost node, partition)
        // keeps its TCP connection open and sends no FIN: without a deadline
        // its session, name and functions would live forever.
        let idle =
            (config.idle_timeout_ms > 0).then(|| Duration::from_millis(config.idle_timeout_ms));
        let max_message_bytes = config.max_message_bytes;

        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let query = url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes());
        let mut declared = headers
            .get_all(iii_sdk::protocol::WORKER_NAMESPACE_HEADER)
            .iter()
            .map(|value| std::borrow::Cow::Borrowed(value.as_bytes()))
            .chain(
                query
                    .filter(|(key, _)| key == "iii_worker_namespace")
                    .map(|(_, value)| std::borrow::Cow::Owned(value.into_owned().into_bytes())),
            );
        let handshake_namespace = declared
            .next()
            .map(|encoded| {
                anyhow::ensure!(
                    declared.next().is_none(),
                    "duplicate worker namespace declaration"
                );
                let ns = String::from_utf8(URL_SAFE_NO_PAD.decode(encoded)?)?;
                anyhow::ensure!(!ns.trim().is_empty(), "empty worker namespace declaration");
                Ok::<_, anyhow::Error>(Arc::<str>::from(ns))
            })
            .transpose()?;
        // On the sealed listener the run token binds the connection to its sealed run, or
        // nothing does: there is no auth function and no other session.
        let check_client =
            !config.fx_sealed && self.fx_seal.has_check_token(&headers) == Some(true);
        let sealed = config.fx_sealed.then(|| {
            crate::fx::seal::listener::bearer(&headers)
                .and_then(|token| self.fx_seal.bond_for(token, tokio::time::Instant::now()))
        });
        let session = match sealed {
            Some(Some(bond)) => Ok(crate::fx::seal::listener::sealed_session(
                Arc::new(self.clone()),
                config,
                peer,
                bond,
            )),
            Some(None) => Err(ErrorBody::new(
                iii_sandbox_contract::FX_SEAL_UNBOUND,
                "this listener accepts only the run token of an armed or live sealed run",
            )),
            None => {
                rbac_session::handle_session(peer, Arc::new(self.clone()), config, uri, headers)
                    .await
            }
        };
        let session = match session {
            Ok(session) => session,
            Err(err) => {
                let error_msg = serde_json::json!({
                    "type": "error",
                    "error": { "code": err.code, "message": err.message }
                });
                let _ = ws_tx
                    .send(WsMessage::Text(error_msg.to_string().into()))
                    .await;
                let _ = ws_tx.send(WsMessage::Close(None)).await;
                return Ok(());
            }
        };
        let bond = session.fx_seal.clone();

        // A reattach can retire the previous socket. Check the new declaration
        // before admitting any frames, using this socket's authenticated session.
        if let Some(ns) = &handshake_namespace
            && let Some(rejected) = self.admission_rejection(&session, Some(ns))
        {
            // No connection id yet: the record names the peer, or the worker of a run token.
            self.record_rejected(&rejected, bond.as_deref(), || peer.to_string());
            ws_tx
                .send(WsMessage::Text(serde_json::to_string(&rejected)?.into()))
                .await?;
            ws_tx.send(WsMessage::Close(None)).await?;
            return Ok(());
        }
        let (tx, mut rx) = mpsc::channel::<Outbound>(OUTBOUND_QUEUE);
        let mut worker = WorkerConnection::with_session(tx.clone(), session);
        worker.handshake_namespace = handshake_namespace;
        worker.fx_check_client = check_client;
        if let Err(reason) = self.worker_registry.install_identity_fx(&mut worker) {
            anyhow::bail!("the limits of the worker do not hold: {reason}");
        }
        if let Some(bond) = bond
            && !self.fx_seal_bind(&mut worker, &bond)
        {
            let error_msg = serde_json::json!({
                "type": "error",
                "error": {
                    "code": iii_sandbox_contract::FX_SEAL_UNBOUND,
                    "message": "the sealed run of this run token has ended",
                }
            });
            let _ = ws_tx
                .send(WsMessage::Text(error_msg.to_string().into()))
                .await;
            let _ = ws_tx.send(WsMessage::Close(None)).await;
            self.fx_seal_connection_closed(worker.id, worker.fx_seal.as_ref());
            return Ok(());
        }
        worker.activity = ws_rx.activity();
        let writer_worker = worker.clone();
        let writer_engine = self.clone();

        let ping = Arc::new(tokio::sync::Notify::new());
        let writer_ping = ping.clone();
        let writer = iii_compose_base::task::spawn(async move {
            // The messages queued meanwhile go out with the first, up to
            // `WRITER_BATCH`, and one flush writes them all: a burst (an
            // event's activations, the answers to concurrent calls) costs one
            // write, not one per message.
            loop {
                // A ping goes ahead of queued messages, so a backlog cannot
                // hold it back (one already being written still goes first).
                let outbound = tokio::select! {
                    biased;
                    _ = writer_ping.notified() => Outbound::Raw(WsMessage::Ping(Default::default())),
                    outbound = rx.recv() => match outbound {
                        Some(outbound) => outbound,
                        None => break,
                    },
                };
                let mut next = Some(outbound);
                let mut queued = 0;
                while let Some(outbound) = next.take() {
                    match writer_engine
                        .feed_outbound(&writer_worker, &mut ws_tx, outbound, peer)
                        .await
                    {
                        Ok(ControlFlow::Continue(())) => {}
                        Ok(ControlFlow::Break(())) | Err(_) => return,
                    }
                    queued += 1;
                    if queued < WRITER_BATCH {
                        next = rx.try_recv().ok();
                    }
                }
                if ws_tx.flush().await.is_err() {
                    break;
                }
            }
        });
        let _ = worker.writer.set(writer.abort_handle());

        // Mark before registering: from the moment this connection is
        // discoverable, a Reattach targeting it can rely on this read loop
        // to exit on eviction and run the cleanup.
        worker
            .has_reader
            .store(true, std::sync::atomic::Ordering::SeqCst);

        tracing::debug!(worker_id = %worker.id, peer = %peer, "Assigned worker ID");
        self.worker_registry.register_worker(worker.clone());
        self.fx_seal_registered(&worker);
        // Must precede the read loop: the connection's namespace arrives later,
        // on `engine::workers::register`, and registrations sent before it must
        // queue rather than land in `DEFAULT_NAMESPACE`.
        self.begin_namespace_resolution(&worker);

        // Send worker ID back to the worker, along with the secret it must
        // present to reattach (retire this connection) after a reconnect.
        self.send_msg(
            &worker,
            Message::WorkerRegistered {
                worker_id: worker.id.to_string(),
                reattach_token: Some(worker.reattach_token.to_string()),
                // Older SDKs ignore the field; new ones enable `observe()` and
                // local dispatch only when it lists the feature.
                features: crate::protocol::engine_features(),
            },
        )
        .await;

        self.observers.emit(
            DEFAULT_NAMESPACE,
            crate::observer::events::ON_WORKERS_CHANGED,
            || {
                Some(serde_json::json!({
                    "event": "worker_connected",
                    "worker_id": worker.id.to_string(),
                }))
            },
        );

        // What a forwarded call keeps of its caller.
        let shared = Arc::new(worker.clone());
        let mut oversized_warnings = OversizedWarnings::default();
        let mut report_hold = crate::observer::ReportHold::default();
        let watchdog = idle.map(|idle| self.spawn_idle_watchdog(&worker, peer, idle, ping));
        let mut admission: Option<FxAdmission> = None;
        let mut staged = VecDeque::new();
        let mut staged_bytes = 0;
        let result = loop {
            let waiting = admission.is_some();
            let frame = tokio::select! {
                // Keep cancellation ahead of socket traffic and replay. A
                // ready admission result dispatches nothing; checking it
                // first preserves an error when eviction is also ready.
                biased;
                admitted = async {
                    match &mut admission {
                        Some(wait) => wait.await,
                        None => std::future::pending().await,
                    }
                }, if waiting => {
                    if let Err(error) = admitted {
                        break Err(error);
                    }
                    admission = None;
                    continue;
                }
                _ = worker.evict.notified() => {
                    tracing::info!(worker_id = %worker.id, peer = %peer, "Worker evicted (reattaching successor or idle_timeout_ms)");
                    break Ok(());
                }
                _ = shutdown_rx.changed() => {
                    tracing::info!(peer = %peer, "Shutdown signal received, closing worker connection");
                    break Ok(());
                }
                frame = async {
                    if !waiting && let Some((inbound, bytes)) = staged.pop_front() {
                        staged_bytes -= bytes;
                        Some(Ok(inbound))
                    } else {
                        ws_rx.next().await
                    }
                } => frame,
            };
            let inbound = match frame {
                Some(Ok(inbound)) => inbound,
                Some(Err(error)) => {
                    tracing::warn!(worker_id = %worker.id, peer = %peer, error = %error, "Worker WebSocket read failed");
                    break Ok(());
                }
                None => break Ok(()),
            };
            // A name holder can stay connected indefinitely. Read control frames
            // and disconnects now, but stage raw data in wire order so a call or
            // observer cannot run under the old (possibly absent) scope. The
            // namespace drain still handles registrations after publication.
            if waiting {
                let bytes = match &inbound {
                    Inbound::Message(WsMessage::Text(text)) => Some(text.len()),
                    Inbound::Message(WsMessage::Binary(bytes)) => Some(bytes.len()),
                    Inbound::Oversized(message) => {
                        Some(message.head.capacity() + message.tail.capacity())
                    }
                    _ => None,
                };
                if let Some(bytes) = bytes {
                    if staged.len() >= MAX_FX_ADMISSION_FRAMES
                        || staged_bytes + bytes > MAX_WAITING_REGISTRATION_BYTES
                    {
                        break Err(anyhow::anyhow!("FX admission staging limit exceeded"));
                    }
                    staged_bytes += bytes;
                    staged.push_back((inbound, bytes));
                    continue;
                }
            }
            let (decoded, bytes) = match inbound {
                Inbound::Oversized(message) => {
                    let envelope = message.envelope();
                    let is_answer = envelope.message_type.as_deref() == Some("invocationresult");
                    let answers = envelope.invocation_id.filter(|_| is_answer);
                    self.record_sent(&worker, SentMessage::Unreadable, answers);
                    self.answer_oversized(
                        &worker,
                        peer,
                        message,
                        max_message_bytes,
                        &mut oversized_warnings,
                    )
                    .await;
                    continue;
                }
                Inbound::Message(WsMessage::Text(text)) => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    if self.forward_frame(&shared, &text) {
                        continue;
                    }
                    (Message::from_frame(&text), text.into())
                }
                Inbound::Message(WsMessage::Binary(bytes)) => {
                    // Telemetry sent during an activation carries its depth for
                    // the `observability::on-log` loop guard.
                    let handled = match worker.inflight_depth() {
                        Some(depth) => {
                            crate::observer::InvocationCtx::scope(
                                Arc::new(crate::observer::InvocationCtx::engine_internal_at(depth)),
                                handle_telemetry_frame(&bytes, &peer),
                            )
                            .await
                        }
                        None => handle_telemetry_frame(&bytes, &peer).await,
                    };
                    if handled {
                        continue;
                    }
                    (Message::from_frame_bytes(&bytes), bytes)
                }
                Inbound::Message(WsMessage::Close(_)) => {
                    self.record_sent(&worker, SentMessage::Close, None);
                    tracing::debug!(peer = %peer, "Worker disconnected");
                    break Ok(());
                }
                Inbound::Message(WsMessage::Ping(payload)) => {
                    let pong = Outbound::Raw(WsMessage::Pong(payload));
                    if waiting {
                        // Do not let a backed-up writer stall cancellation here.
                        let _ = tx.try_send(pong);
                    } else {
                        let _ = tx.send(pong).await;
                    }
                    continue;
                }
                Inbound::Message(WsMessage::Pong(_) | WsMessage::Frame(_)) => continue,
            };
            match decoded {
                Ok(msg) => {
                    if let Some(sent) = SentMessage::of(&msg) {
                        let answers = match &msg {
                            Message::InvocationResult { invocation_id, .. } => Some(*invocation_id),
                            _ => None,
                        };
                        self.record_sent(&worker, sent, answers);
                    }
                    if let Err(error) = self
                        .route_frame(&worker, msg, &mut report_hold, &mut admission)
                        .await
                    {
                        break Err(error);
                    }
                }
                Err(error) => {
                    self.record_sent(&worker, SentMessage::Unreadable, None);
                    self.undecodable_frame(&worker, peer, &bytes, &error).await;
                }
            }
        };

        if let Some(watchdog) = watchdog {
            watchdog.abort();
        }
        writer.abort();
        drop(ws_rx);
        drop(staged);
        drop(admission);
        self.cleanup_worker(&worker).await;
        tracing::debug!(peer = %peer, "Worker disconnected (writer aborted)");
        result
    }

    /// Closes `worker`'s session once its peer has sent no byte for `idle`,
    /// and has the writer ping it after a third of that. It runs beside the
    /// read loop, not in it: that loop can be stuck sending to a writer that
    /// is itself stuck on the silent peer, and would never reach a deadline.
    fn spawn_idle_watchdog(
        &self,
        worker: &WorkerConnection,
        peer: SocketAddr,
        idle: Duration,
        ping: Arc<tokio::sync::Notify>,
    ) -> tokio::task::JoinHandle<()> {
        let worker = worker.clone();
        // The clock starts now, not at the upgrade: the session's auth may
        // have taken longer than `idle`.
        worker.activity.touch();
        iii_compose_base::task::spawn(async move {
            let activity = worker.activity.clone();
            let third = idle / 3;
            let mut next_ping = tokio::time::Instant::now() + third;
            loop {
                // The pause first: a pause ends by touching the clock, then
                // lifting, so an unpaused read sees the touch.
                let paused = activity.is_paused();
                let due = activity.last() + idle;
                let now = tokio::time::Instant::now();
                if now >= due && !paused {
                    break;
                }
                if now >= next_ping {
                    if now >= activity.last() + third {
                        ping.notify_one();
                    }
                    next_ping = now + third;
                }
                // Past `due` only while paused: check again at the next ping.
                let wake = if now < due {
                    due.min(next_ping)
                } else {
                    next_ping
                };
                tokio::time::sleep_until(wake).await;
            }
            tracing::warn!(
                worker_id = %worker.id,
                peer = %peer,
                idle_timeout_ms = idle.as_millis() as u64,
                "Worker sent nothing within idle_timeout_ms; closing its session"
            );
            worker.end_session();
        })
    }

    /// Answers a message the worker sent over its listener's `limit`, which the
    /// reader dropped without buffering it: the sender of an `invokefunction`
    /// gets a `payload_too_large` result, and the caller waiting on an
    /// `invocationresult` gets `payload_too_large` in place of the result, as
    /// if the target had returned it. Anything else is only logged. The
    /// connection stays open either way.
    async fn answer_oversized(
        &self,
        worker: &WorkerConnection,
        peer: SocketAddr,
        message: Oversized,
        limit: usize,
        warnings: &mut OversizedWarnings,
    ) {
        let envelope = message.envelope();
        let function_id = envelope.function_id.clone().unwrap_or_default();
        let error = inbound_payload_too_large_error(message.size, limit);
        let outcome = match (envelope.message_type.as_deref(), envelope.invocation_id) {
            (Some("invokefunction"), Some(invocation_id)) => {
                self.send_msg(
                    worker,
                    Message::InvocationResult {
                        invocation_id,
                        function_id,
                        result: None,
                        error: Some(error),
                        traceparent: None,
                        baggage: None,
                        matched: None,
                        delivered: false,
                    },
                )
                .await;
                "answered the caller"
            }
            (Some("invocationresult"), Some(invocation_id)) => {
                let result = Message::InvocationResult {
                    invocation_id,
                    function_id,
                    result: None,
                    error: Some(error),
                    traceparent: None,
                    baggage: None,
                    matched: None,
                    delivered: false,
                };
                if let Err(error) = self.router_msg_owned(worker, result).await {
                    tracing::warn!(worker_id = %worker.id, error = ?error, "Failed to complete an invocation whose result was too large");
                }
                "completed the invocation"
            }
            _ => "dropped",
        };
        if let Some(suppressed) = warnings.admit() {
            tracing::warn!(
                worker_id = %worker.id,
                peer = %peer,
                size_bytes = message.size,
                limit_bytes = limit,
                message_type = log_excerpt(envelope.message_type.as_deref().unwrap_or("unknown")),
                invocation_id = %crate::logging::display_option(&envelope.invocation_id),
                function_id = log_excerpt(envelope.function_id.as_deref().unwrap_or("")),
                outcome,
                suppressed,
                "Worker message exceeds the inbound limit"
            );
        }
    }

    fn warn_removed_frame(&self, worker: &WorkerConnection, peer: SocketAddr, index: usize) {
        let (removed, replacement) = REMOVED_MESSAGES[index];
        // The connection's own clone is stale; the registry holds the metadata.
        let (name, runtime, version) = self
            .worker_registry
            .workers
            .get(&worker.id)
            .map(|w| (w.name.clone(), w.runtime.clone(), w.version.clone()))
            .unwrap_or_default();
        let unknown = || "unknown".to_string();
        let (name, runtime, version) = (
            name.unwrap_or_else(unknown),
            runtime.unwrap_or_else(unknown),
            version.unwrap_or_else(unknown),
        );
        tracing::warn!(
            worker_id = %worker.id,
            peer = %peer,
            message_type = %removed,
            replacement = %replacement,
            "dropping `{removed}` frames from worker {name} ({runtime} SDK {version}): \
             this engine has no such message; run compose::update worker={name}@latest"
        );
    }

    /// A frame that is not a valid `Message`. A removed message type (see
    /// [`REMOVED_MESSAGES`]) is dropped with one `warn` per connection and
    /// type, naming what replaces it. Anything else is logged, and answered
    /// when it is a request whose sender is waiting: an `observe` with an `id`
    /// gets an `observeresult` error, an `invokefunction` with an
    /// `invocation_id` an `InvocationResult` error.
    async fn undecodable_frame(
        &self,
        worker: &WorkerConnection,
        peer: SocketAddr,
        frame: &[u8],
        error: &serde_json::Error,
    ) {
        let frame = match serde_json::from_slice::<Value>(frame) {
            Ok(Value::Object(frame)) => frame,
            _ => {
                tracing::warn!(peer = %peer, error = ?error, "frame decode error");
                return;
            }
        };
        let message_type = frame.get("type").and_then(Value::as_str);
        if let Some((index, _)) = message_type.and_then(|message_type| {
            REMOVED_MESSAGES
                .iter()
                .enumerate()
                .find(|(_, (removed, _))| *removed == message_type)
        }) {
            if worker.first_removed_message(index) {
                // Name and SDK reach the registry on a spawned task, usually
                // after this frame is read: hold the warning until the
                // namespace resolves. The guard serializes with that
                // transition, so nothing is pushed after it drains.
                let state = self.namespace_states.get(&worker.id);
                if matches!(state.as_deref(), Some(NamespaceState::Pending(..))) {
                    worker
                        .removed_messages_pending
                        .lock()
                        .expect("pending warnings poisoned")
                        .push((index, peer));
                } else {
                    drop(state);
                    self.warn_removed_frame(worker, peer, index);
                }
            }
            return;
        }
        tracing::warn!(peer = %peer, error = ?error, "frame decode error");
        match message_type {
            Some("observe") => {
                if let Some(id) = frame.get("id").and_then(Value::as_str) {
                    self.observers.notify(
                        worker.id,
                        Message::ObserveResult {
                            id: id.to_string(),
                            state: crate::protocol::ObserverState::Error,
                            error: Some(ErrorBody::new(
                                crate::protocol::observe_codes::INVALID_ARGS,
                                format!("the observe message does not decode: {error}"),
                            )),
                            warnings: Vec::new(),
                        },
                    );
                }
            }
            Some("invokefunction") => {
                if let Some(invocation_id) = frame
                    .get("invocation_id")
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok())
                {
                    let function_id = frame
                        .get("function_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    self.send_msg(
                        worker,
                        Message::InvocationResult {
                            invocation_id,
                            function_id,
                            result: None,
                            error: Some(ErrorBody::new(
                                "deserialization_error",
                                format!("the invokefunction message does not decode: {error}"),
                            )),
                            traceparent: None,
                            baggage: None,
                            matched: None,
                            delivered: false,
                        },
                    )
                    .await;
                }
            }
            _ => {}
        }
    }

    /// Handles OTEL-only WebSocket connections.
    ///
    /// SDKs open a second WS exclusively for OpenTelemetry (OTLP/MTRC/LOGS
    /// binary frames). Routing that traffic through `handle_worker` would
    /// pollute `worker_registry` with ghost rows that have no metadata, no
    /// functions, and no pid — doubling the worker count, inflating the
    /// `workers_active` metric, and adding noise to `Worker registered`
    /// logs. This handler performs the same RBAC handshake as a normal
    /// worker connection but skips `worker_registry.register_worker`, and
    /// only accepts telemetry binary frames on the inbound side.
    pub async fn handle_otel(
        &self,
        socket: WebSocket,
        peer: SocketAddr,
        uri: Uri,
        headers: HeaderMap,
        config: Arc<WorkerManagerConfig>,
        mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        // `/otel` keeps axum's socket; only worker connections need raw frames.
        use axum::extract::ws::Message as WsMessage;

        tracing::debug!(peer = %peer, "OTEL connection opened");
        let (mut ws_tx, mut ws_rx) = socket.split();

        // Reuse the worker RBAC gate so OTEL traffic can't bypass auth.
        if let Err(err) =
            rbac_session::handle_session(peer, Arc::new(self.clone()), config, uri, headers).await
        {
            let error_msg = serde_json::json!({
                "type": "error",
                "error": { "code": err.code, "message": err.message }
            });
            let _ = ws_tx
                .send(WsMessage::Text(error_msg.to_string().into()))
                .await;
            let _ = ws_tx.send(WsMessage::Close(None)).await;
            return Ok(());
        }

        loop {
            tokio::select! {
                frame = ws_rx.next() => {
                    match frame {
                        Some(Ok(WsMessage::Binary(bytes))) => {
                            if !handle_telemetry_frame(&bytes, &peer).await {
                                tracing::warn!(peer = %peer, "Unrecognized binary frame on /otel (dropping)");
                            }
                        }
                        Some(Ok(WsMessage::Text(_))) => {
                            // /otel is binary-only. Text frames here are a
                            // protocol mistake — ignore rather than crash.
                            tracing::debug!(peer = %peer, "Ignoring text frame on /otel");
                        }
                        Some(Ok(WsMessage::Close(_))) => {
                            tracing::debug!(peer = %peer, "OTEL peer closed");
                            break;
                        }
                        Some(Ok(WsMessage::Ping(payload))) => {
                            let _ = ws_tx.send(WsMessage::Pong(payload)).await;
                        }
                        Some(Ok(WsMessage::Pong(_))) => {}
                        Some(Err(_)) | None => break,
                    }
                }
                _ = shutdown_rx.changed() => {
                    tracing::debug!(peer = %peer, "Shutdown signal received, closing OTEL connection");
                    let _ = ws_tx.send(WsMessage::Close(None)).await;
                    break;
                }
            }
        }

        tracing::debug!(peer = %peer, "OTEL connection closed");
        Ok(())
    }

    pub(crate) async fn cleanup_worker(&self, worker: &WorkerConnection) {
        // Run this connection's teardown exactly once, with COMPLETION
        // visible to every caller: the loser of the claim waits for the
        // winner to finish instead of returning early. "cleanup_worker
        // returned" must always mean "the slate is clean" — a reattach that
        // returned while a concurrent exit-path teardown was still mid-flight
        // would let the successor's replay race the remaining removals, which
        // is exactly the bug this path exists to close. No double
        // worker_disconnected event, no double death metrics.
        if worker
            .cleanup_claimed
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            tracing::debug!(worker_id = %worker.id, "Cleanup already running or done; awaiting completion");
            let mut done = worker.cleanup_done.subscribe();
            let _ = done.wait_for(|done| *done).await;
            return;
        }

        worker.fx_bindings.close();
        self.fx_seal_connection_closed(worker.id, worker.fx_seal.as_ref());

        // Before snapshotting anything: a drain can be running concurrently on
        // the `engine::workers::register` task (worker disconnects right after
        // sending it), and would otherwise keep registering functions for the
        // rest of the teardown — after the snapshot below has decided what to
        // release. Those would leak, with `function_owners` pointing at a dead
        // worker. Aborting stops the drain at its next message.
        self.abort_namespace_resolution(worker);

        // Observers this connection created wait (suspended) for a Reattach;
        // observers on or targeting its functions follow the function removals
        // below.
        self.observers
            .connection_closed(worker.id, worker.reattach_token);

        self.release_functions(worker).await;

        {
            let mut worker_invocations = worker.invocations.lock();
            tracing::debug!(worker_id = %worker.id, invocations = ?worker_invocations, "Worker invocations");
            for (id, _) in worker.executions.lock().drain() {
                worker.forget_inflight_depth(&id);
            }
            // Halted without the lock: the end of a forwarded call takes it.
            let ended = std::mem::take(&mut *worker_invocations);
            drop(worker_invocations);
            for (invocation_id, generation) in ended {
                tracing::debug!(invocation_id = %invocation_id, "Halting invocation");
                self.invocations.halt_generation(&invocation_id, generation);
            }
        }

        self.channel_manager
            .remove_channels_by_worker(&worker.id)
            .await;
        // Release every worker-name lease this connection holds, a lease a
        // `Reattach` moved to it but it never claimed included. By owner, so
        // a restart that already reclaimed a name is not clobbered.
        self.release_worker_names(worker.id, None);
        self.worker_registry.unregister_worker(&worker.id);
        // Cancel the grace timer task (a no-op if it already fired) so its
        // `engine`/`worker` clones drop now instead of at the grace deadline.
        // (The connection state was already flipped to `Aborted` above, which is
        // what stops a still-running drain; this frees the idle sleep task.)
        self.cancel_namespace_grace_timer(&worker.id);

        // Dropped last: every teardown step above resolves the connection's
        // namespace through `connection_namespace`, which reads this entry.
        // Any registration still buffered here dies with the connection — its
        // worker is gone, so there is nothing to register.
        self.namespace_states.remove(&worker.id);

        self.observers.emit(
            DEFAULT_NAMESPACE,
            crate::observer::events::ON_WORKERS_CHANGED,
            || {
                Some(serde_json::json!({
                    "event": "worker_disconnected",
                    "worker_id": worker.id.to_string(),
                }))
            },
        );

        worker.cleanup_done.send_replace(true);
        tracing::debug!(worker_id = %worker.id, "Worker cleaned up");
    }

    /// Removes the functions `worker` registered and still owns, and returns their ids.
    async fn release_functions(&self, worker: &WorkerConnection) -> Vec<String> {
        let mut released = Vec::new();
        let regular_functions = worker.get_regular_function_ids().await;
        let external_functions = worker.get_external_function_ids().await;

        tracing::debug!(worker_id = %worker.id, functions = ?regular_functions, "Worker registered functions");
        for function_id in regular_functions.iter() {
            if !self.release_function_if_owner(
                &worker.id,
                &self.connection_namespace(worker),
                function_id,
            ) {
                tracing::debug!(
                    worker_id = %worker.id,
                    function_id = %function_id,
                    "Skipping function removal — owner changed (another worker registered after)"
                );
                continue;
            }
            released.push(function_id.clone());
        }

        if !external_functions.is_empty() {
            let http_module = self
                .service_registry
                .get_service::<HttpFunctionsWorker>("http_functions");
            let namespace = self.connection_namespace(worker);
            for function_id in external_functions.iter() {
                let owner_key = (namespace.clone(), function_id.clone());
                let request = PublicationRequest::new(&self.publication_gates, owner_key.clone());
                let publication = request.gate.committed.lock().await;
                let removed = fx_graph::defer_refresh(|| {
                    let _publication = publication;
                    let _mutation = request.gate.mutation.lock().unwrap();
                    // The ownership check and the removal happen under the owner
                    // entry's lock (as `release_function_if_owner`): a racing
                    // `RegisterFunction` claim waits for it, so the new owner's
                    // registration — and its options — is never what goes. Ownership itself is kept through the rest of the
                    // teardown and CAS-released at the end, so a claim landing
                    // after this aborts the remaining steps.
                    if !self.remove_external_function_if_owner(
                        &worker.id,
                        &namespace,
                        function_id,
                        http_module.as_deref(),
                    ) {
                        tracing::debug!(
                            worker_id = %worker.id,
                            function_id = %function_id,
                            "Skipping external function removal — owner changed"
                        );
                        return false;
                    }
                    if self
                        .function_owners
                        .get(&owner_key)
                        .is_some_and(|r| r.0 == worker.id)
                    {
                        self.service_registry
                            .remove_function_from_services(&namespace, function_id);
                    }
                    // CAS-release ownership. A racing claim will have overwritten
                    // the entry with a new owner id; that predicate fails and we
                    // leave their ownership intact.
                    self.function_owners
                        .remove_if(&owner_key, |_, (owner, _kind)| *owner == worker.id);
                    true
                });
                if removed {
                    released.push(function_id.clone());
                }
            }
        }
        released
    }

    /// Takes the ownership lease on `(namespace, function_id)` for `worker_id`.
    ///
    /// Fails when a *different* worker still present in `worker_registry` holds
    /// the lease: two live workers in one namespace exporting the same id is
    /// ambiguous routing, and silently letting the newcomer win would strand
    /// the incumbent's handler. A lease held by a worker that has already gone
    /// away is taken over (the fast-restart path), and a re-claim by the same
    /// worker is idempotent. An id the engine registered itself (a builtin,
    /// an engine-hosted source) has the engine as its host, so it is never
    /// free.
    ///
    /// The check and the write share one `DashMap` entry lock, so two
    /// concurrent claims cannot both observe a free lease.
    fn claim_function(
        &self,
        namespace: &str,
        worker_id: Uuid,
        function_id: &str,
    ) -> Result<(), NamespaceConflict> {
        self.check_or_claim_in(
            namespace,
            worker_id,
            function_id,
            InvocationKind::Regular,
            true,
        )
    }

    /// True when `worker_id`'s connection has entered teardown — its namespace
    /// resolution has been `Aborted` (the first step of `cleanup_worker`). Such
    /// a connection is on its way out even if `worker_registry` has not swept it
    /// yet, so it must not block a fresh claim on the name it held.
    fn is_connection_tearing_down(&self, worker_id: &Uuid) -> bool {
        matches!(
            self.namespace_states.get(worker_id).as_deref(),
            Some(NamespaceState::Aborted(_))
        )
    }

    /// Whether the connection of `worker_id` is open: its cleanup has not begun.
    fn is_connected(&self, worker_id: &Uuid) -> bool {
        self.worker_registry
            .get_worker(worker_id)
            .is_some_and(|worker| {
                !worker
                    .cleanup_claimed
                    .load(std::sync::atomic::Ordering::SeqCst)
            })
    }

    /// Takes the ownership lease on `(namespace, worker_name)` for `worker_id`.
    ///
    /// Fails when a *different* worker that is still live in this namespace holds
    /// the name: one live worker name per namespace, period (this includes the
    /// SDK's default `hostname:pid`). The loser is rejected and its connection
    /// closed by the caller.
    ///
    /// "Live" is deliberately narrower than "present in `worker_registry`": an
    /// owner whose connection is tearing down (`is_connection_tearing_down`) is
    /// treated as gone, so a worker that reconnects during its own teardown
    /// window reclaims its name instead of being rejected. A lease held by a
    /// worker already removed from the registry is likewise taken over, and a
    /// re-claim by the same worker is idempotent.
    ///
    /// The check and the write share one `DashMap` entry lock, so two concurrent
    /// claims cannot both observe a free lease.
    pub(crate) fn claim_worker_name(
        &self,
        namespace: &str,
        worker_id: Uuid,
        worker_name: &str,
    ) -> Result<(), NamespaceConflict> {
        let standing = self.standing_of(&worker_id);
        if let Err(refused) = self
            .identities
            .check_name(&standing, namespace, worker_name)
        {
            tracing::warn!(%worker_id, %namespace, %worker_name, reason = %refused.message, "refusing a worker name");
            return Err(NamespaceConflict {
                namespace: namespace.to_string(),
                name: worker_name.to_string(),
                owner_worker_id: crate::identity::OWNER_BY_IDENTITY.to_string(),
            });
        }
        let key = (namespace.to_string(), worker_name.to_string());
        match self.worker_name_owners.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(mut occupied) => {
                let previous = *occupied.get();
                if previous != worker_id
                    && !self.gives_way(&previous, &standing)
                    && self.worker_registry.workers.contains_key(&previous)
                    && !self.is_connection_tearing_down(&previous)
                {
                    return Err(NamespaceConflict {
                        namespace: namespace.to_string(),
                        name: worker_name.to_string(),
                        owner_worker_id: previous.to_string(),
                    });
                }
                occupied.insert(worker_id);
            }
            dashmap::mapref::entry::Entry::Vacant(vacant) => {
                vacant.insert(worker_id);
            }
        }
        Ok(())
    }

    /// [`Self::claim_worker_name`], except that on a listener with
    /// `worker_name_conflict: wait` a held name is waited for: claimed again
    /// each time a lease is released, until the claim succeeds. So does the
    /// replacement of an open handover ([`handover`]), on any listener. The
    /// wait ends with the conflict when the waiting connection itself goes
    /// away first, or when its handover closes.
    /// Its registrations stay queued meanwhile, since its namespace is not
    /// resolved yet.
    ///
    /// `fx` is what the connection announced: a replacement gets it here, before
    /// it waits, and any other after the claim, from the caller.
    pub(crate) async fn claim_worker_name_or_wait(
        &self,
        namespace: &str,
        worker_id: Uuid,
        worker_name: &str,
        isolation: Option<&str>,
        fx: &mut Option<AnnouncedFx>,
    ) -> Result<(), NamespaceConflict> {
        let key = (namespace.to_string(), worker_name.to_string());
        let token = isolation.and_then(|value| value.strip_prefix(handover::REPLACEMENT_PREFIX));
        let refused = |owner: String| NamespaceConflict {
            namespace: namespace.to_string(),
            name: worker_name.to_string(),
            owner_worker_id: owner,
        };
        if let Some(worker) = self.worker_registry.get_worker(&worker_id)
            && worker.replaced.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(refused(String::new()));
        }
        let mut replacing = false;
        let mut logged = false;
        loop {
            // Listening before the claim: a release between the two still
            // wakes this wait.
            let released = self.worker_names_released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if !replacing
                && let Some(token) = token
                && self.awaits_replacement(&key, token)
            {
                // Another has its place: it never takes the name by being first to a free one.
                if !self.joins_handover(&key, worker_id, Some(token)) {
                    return Err(refused(String::new()));
                }
                replacing = true;
            }
            // A replacement is given the name by `complete`, and by nothing else. Asked before
            // the owner is read: `complete` sets the owner before it ends the handover.
            let open = replacing && self.is_replacement(&key, worker_id);
            let owner = self.worker_name_owners.get(&key).map(|owner| *owner);
            let claimed = if !replacing || owner == Some(worker_id) {
                self.claim_worker_name(namespace, worker_id, worker_name)
            } else {
                let conflict = refused(owner.map(|id| id.to_string()).unwrap_or_default());
                if !open {
                    return Err(conflict);
                }
                Err(conflict)
            };
            let conflict = match claimed {
                Ok(()) => {
                    // A connection whose cleanup began may already have
                    // released its leases: one claimed now would outlive it.
                    let tearing_down =
                        self.worker_registry
                            .get_worker(&worker_id)
                            .is_none_or(|worker| {
                                worker
                                    .cleanup_claimed
                                    .load(std::sync::atomic::Ordering::SeqCst)
                            });
                    if !tearing_down {
                        return Ok(());
                    }
                    self.release_worker_names(worker_id, Some(&key));
                    return Err(refused(String::new()));
                }
                Err(conflict) => conflict,
            };
            let Some(waiter) = self.worker_registry.get_worker(&worker_id) else {
                return Err(conflict);
            };
            // Asked first: on a `wait` listener too, a handover with no token has to know
            // which connection is the replacement.
            let joined = replacing || self.joins_handover(&key, worker_id, None);
            if !joined && !waits_for_its_name(&waiter) {
                return Err(conflict);
            }
            // `complete` waits for the registrations of the replacement, and those wait for its
            // effect sets.
            if joined && let Some((fx, scope)) = fx.take() {
                self.set_worker_fx(&worker_id, fx, scope);
            }
            // The register cancelled the grace timer before it came here. If
            // the timer had already drained (a register later than the grace
            // period), the queued registrations are registered: waiting would
            // only hold the name back, so refuse.
            if self.already_fixed_namespace(&worker_id).is_some() {
                return Err(conflict);
            }
            if !logged {
                logged = true;
                tracing::warn!(
                    worker_id = %worker_id,
                    holder = %conflict.owner_worker_id,
                    namespace = %namespace,
                    worker_name = %worker_name,
                    "Worker name held by a live worker; waiting for it"
                );
            }
            let mut waiter_done = waiter.cleanup_done.subscribe();
            // A waiter already gone must not claim on a release that came with it.
            tokio::select! {
                biased;
                _ = waiter_done.wait_for(|done| *done) => return Err(conflict),
                _ = released => {}
            }
        }
    }

    /// Releases the worker-name leases `worker_id` holds (only `only`, when
    /// given) and wakes the connections waiting for a name. A lease a racing
    /// restart already took over names another owner and is left alone.
    pub(crate) fn release_worker_names(&self, worker_id: Uuid, only: Option<&(String, String)>) {
        let mut released = false;
        self.worker_name_owners.retain(|key, owner| {
            let release = *owner == worker_id && only.is_none_or(|only| only == key);
            released |= release;
            !release
        });
        if released {
            self.worker_names_released.notify_waiters();
        }
    }

    /// Rejects a worker registration that lost a `(namespace, worker_name)`
    /// conflict: tells the loser why, then closes its connection. Unlike a
    /// function-id conflict (one refused id, connection kept), a duplicate live
    /// worker name is fatal — the SDKs treat `RegistrationRejected` as a
    /// no-reconnect error.
    pub(crate) async fn reject_worker_registration(
        &self,
        worker_id: Uuid,
        conflict: NamespaceConflict,
    ) {
        let Some(worker) = self.worker_registry.get_worker(&worker_id) else {
            return;
        };
        tracing::warn!(
            rejected_worker = %worker_id,
            owner = %conflict.owner_worker_id,
            namespace = %conflict.namespace,
            worker_name = %conflict.name,
            "Worker name already held by a live worker in this namespace — registration rejected"
        );
        let message = Message::RegistrationRejected {
            code: WORKER_NAMESPACE_CONFLICT.to_string(),
            namespace: conflict.namespace,
            worker_name: Some(conflict.name),
            function_id: None,
            publication_id: None,
            owner_worker_id: conflict.owner_worker_id,
        };
        if worker.writer.get().is_none() {
            // In-process connections do not have a WebSocket writer to acknowledge.
            self.send_msg(&worker, message).await;
            let _ = worker
                .channel
                .send(Outbound::Raw(WsMessage::Close(None)))
                .await;
            return;
        }

        self.record_rejected(&message, worker.fx_seal.as_deref(), || {
            self.worker_label(&worker)
        });
        let (flushed, written) = oneshot::channel();
        // Effect set admission waits for this task on failure, not just for queueing
        // the rejection. The reader keeps staging data and listening for peer
        // disconnects, eviction and shutdown while the writer has its chance.
        let write = async {
            worker
                .channel
                .send(Outbound::RegistrationRejection { message, flushed })
                .await
                .is_ok()
                && written.await.is_ok()
        };
        match tokio::time::timeout(REGISTRATION_REJECTION_WRITE_TIMEOUT, write).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(%worker_id, "Writer did not flush the worker-name rejection")
            }
            Err(_) => tracing::debug!(%worker_id, "Timed out writing the worker-name rejection"),
        }
    }

    /// Formerly silent refusals remain silent for legacy requests. Only an
    /// explicitly negotiated attempt can acquire a publication receipt.
    async fn reject_publication_attempt(
        &self,
        worker: &WorkerConnection,
        namespace: &str,
        function_id: &str,
        publication_id: Option<Uuid>,
        code: &str,
    ) {
        if let Some(publication_id) = publication_id {
            self.send_msg(
                worker,
                Message::RegistrationRejected {
                    code: code.to_owned(),
                    namespace: namespace.to_owned(),
                    worker_name: None,
                    function_id: Some(function_id.to_owned()),
                    owner_worker_id: String::new(),
                    publication_id: Some(publication_id),
                },
            )
            .await;
        }
    }

    async fn reject_function_claim(
        &self,
        worker: &WorkerConnection,
        conflict: NamespaceConflict,
        publication_id: Option<Uuid>,
    ) {
        let owner = Uuid::parse_str(&conflict.owner_worker_id)
            .ok()
            .and_then(|owner| self.worker_registry.get_worker_name(&owner));
        worker.note_refused(&conflict.name, Some(owner));
        self.send_msg(
            worker,
            Message::RegistrationRejected {
                code: FUNCTION_NAMESPACE_CONFLICT.to_string(),
                namespace: conflict.namespace,
                worker_name: None,
                function_id: Some(conflict.name),
                owner_worker_id: conflict.owner_worker_id,
                publication_id,
            },
        )
        .await;
    }

    /// HTTP-invocation variant of `claim_function`.
    fn claim_external_function(
        &self,
        namespace: &str,
        worker_id: Uuid,
        function_id: &str,
    ) -> Result<(), NamespaceConflict> {
        self.check_or_claim_in(
            namespace,
            worker_id,
            function_id,
            InvocationKind::External,
            true,
        )
    }

    /// Claims `(namespace, function_id)` for `worker_id` under `kind`, rejecting
    /// if a DIFFERENT live worker already owns it — regardless of the kind that
    /// owner registered under. Regular and HTTP-invocation registrations share
    /// this one owner map (and one `FunctionsRegistry`), so the check and the
    /// write are a single `DashMap` entry lock: two concurrent claims of the
    /// same key — one Regular, one External — cannot both observe a free lease,
    /// which is what the prior two-map design allowed. On takeover (a departed
    /// or tearing-down previous owner) the entry is overwritten with the new
    /// `(worker_id, kind)`, so a later restart that changes kind is reflected.
    ///
    /// A key with no owner entry whose function is registered anyway was
    /// registered by the engine (only worker registrations take an entry):
    /// the engine hosts it, so the claim fails and the engine's function
    /// stays. A worker's own registrations leave the registry before their
    /// entry does, under the entry's lock, so a key a worker released is
    /// never mistaken for one the engine hosts.
    ///
    /// A key a worker listener calls itself is refused to every client of a
    /// listener with `rbac`, also while nobody holds it: whoever answers it
    /// decides about the other clients. The id is the final one here, after
    /// the registration hook and the prefix.
    fn check_or_claim_in(
        &self,
        namespace: &str,
        worker_id: Uuid,
        function_id: &str,
        kind: InvocationKind,
        commit: bool,
    ) -> Result<(), NamespaceConflict> {
        let kind_label = match kind {
            InvocationKind::Regular => "Function",
            InvocationKind::External => "External function",
        };
        let key = (namespace.to_string(), function_id.to_string());
        let entry = self.function_owners.entry(key);
        if self.a_listener_calls(namespace, function_id) && self.is_client(&worker_id) {
            tracing::warn!(
                namespace = %namespace,
                function_id = %function_id,
                rejected_worker_id = %worker_id,
                "{kind_label} '{function_id}' in namespace '{namespace}' is called by a worker \
                 listener itself; rejecting registration from worker {worker_id}. Host it on a \
                 worker that connects through a listener without `rbac`."
            );
            return Err(NamespaceConflict {
                namespace: namespace.to_string(),
                name: function_id.to_string(),
                owner_worker_id: RESERVED_FOR_LISTENER.to_string(),
            });
        }
        let standing = self.standing_of(&worker_id);
        if let Err(refused) = self
            .identities
            .claim_id(&standing, namespace, function_id, commit)
        {
            tracing::warn!(%worker_id, %namespace, %function_id, reason = %refused.message, "refusing a registration");
            return Err(NamespaceConflict {
                namespace: namespace.to_string(),
                name: function_id.to_string(),
                owner_worker_id: crate::identity::OWNER_BY_IDENTITY.to_string(),
            });
        }
        match entry {
            dashmap::mapref::entry::Entry::Occupied(mut occupied) => {
                let (previous, _prev_kind) = *occupied.get();
                if previous != worker_id
                    && !self.gives_way(&previous, &standing)
                    && self.worker_registry.workers.contains_key(&previous)
                    && !self.is_connection_tearing_down(&previous)
                {
                    return Err(self.conflict(
                        kind_label,
                        namespace,
                        function_id,
                        worker_id,
                        previous,
                    ));
                }
                if !commit {
                    return Ok(());
                }
                // The connection of a replaced worker is still open: its facts hold for a call
                // that finds it, until the new registration puts its own in their place.
                if previous != worker_id && !self.is_connected(&previous) {
                    self.fx_graphs.disconnect(namespace, function_id, &previous);
                }
                occupied.insert((worker_id, kind));
            }
            dashmap::mapref::entry::Entry::Vacant(vacant) => {
                if self
                    .functions
                    .with_function(namespace, function_id, |function| function.is_some())
                {
                    return Err(self.engine_hosted_conflict(
                        kind_label,
                        namespace,
                        function_id,
                        worker_id,
                    ));
                }
                if commit {
                    vacant.insert((worker_id, kind));
                }
            }
        }
        Ok(())
    }

    /// The conflict of a worker registering an id the engine hosts. No
    /// worker owns the id, so the rejection names none.
    fn engine_hosted_conflict(
        &self,
        kind: &str,
        namespace: &str,
        function_id: &str,
        rejected: Uuid,
    ) -> NamespaceConflict {
        let rejected_name = self.worker_registry.get_worker_name(&rejected);
        tracing::warn!(
            namespace = %namespace,
            function_id = %function_id,
            rejected_worker_name = %rejected_name.as_deref().unwrap_or("<unknown>"),
            rejected_worker_id = %rejected,
            "{kind} '{function_id}' in namespace '{namespace}' is hosted by the engine; \
             rejecting registration from worker {rejected}. Register the function under \
             another id."
        );
        NamespaceConflict {
            namespace: namespace.to_string(),
            name: function_id.to_string(),
            owner_worker_id: String::new(),
        }
    }

    fn conflict(
        &self,
        kind: &str,
        namespace: &str,
        function_id: &str,
        rejected: Uuid,
        owner: Uuid,
    ) -> NamespaceConflict {
        use colored::Colorize;
        let owner_name = self.worker_registry.get_worker_name(&owner);
        let rejected_name = self.worker_registry.get_worker_name(&rejected);
        let owner_label = owner_name.as_deref().unwrap_or("<unknown>");
        let rejected_label = rejected_name.as_deref().unwrap_or("<unknown>");
        // Colored inline; the structured fields below stay plain for parsing.
        // `colored` auto-disables when the sink is not a TTY (e.g. a log file).
        let fid_c = function_id.yellow();
        let ns_c = namespace.cyan();
        let owner_c = owner_label.green();
        let rejected_c = rejected_label.red();
        tracing::warn!(
            namespace = %namespace,
            function_id = %function_id,
            owner_worker_name = %owner_label,
            owner_worker_id = %owner,
            rejected_worker_name = %rejected_label,
            rejected_worker_id = %rejected,
            "{kind} '{fid_c}' in namespace '{ns_c}' is already owned by live worker \
             '{owner_c}' ({owner}); rejecting registration from worker '{rejected_c}' \
             ({rejected}). Only one worker per namespace may own a function id — rename the \
             function or use a different namespace."
        );
        NamespaceConflict {
            namespace: namespace.to_string(),
            name: function_id.to_string(),
            owner_worker_id: owner.to_string(),
        }
    }

    /// Atomically removes `function_id` from the engine ONLY if `worker_id`
    /// is still the recorded owner. Returns true if the removal occurred.
    /// Holds the `function_owners` entry (shard write lock) across the
    /// engine-global removal: `claim_function`'s `insert` serializes behind
    /// the same lock, so a racing claim can never land between the ownership
    /// check and `remove_function_from_engine` — the window that let a stale
    /// connection's cleanup delete its reconnected successor's fresh
    /// registration. NOTE: `remove_function_from_engine` must never touch
    /// `function_owners`, or this deadlocks.
    /// `namespace` must be the owning connection's effective namespace — the
    /// caller holds the `WorkerConnection`, so it is passed in rather than
    /// re-derived from the registry (which would silently fall back to
    /// `DEFAULT_NAMESPACE` for a connection already unregistered).
    fn release_function_if_owner(
        &self,
        worker_id: &Uuid,
        namespace: &str,
        function_id: &str,
    ) -> bool {
        fx_graph::defer_refresh(|| {
            match self
                .function_owners
                .entry((namespace.to_string(), function_id.to_string()))
            {
                dashmap::mapref::entry::Entry::Occupied(entry) if entry.get().0 == *worker_id => {
                    self.publication_ids.remove(entry.key());
                    self.fx_graphs.disconnect(namespace, function_id, worker_id);
                    self.remove_function_from_engine(namespace, function_id);
                    self.record_release(worker_id, namespace, function_id);
                    entry.remove();
                    true
                }
                _ => false,
            }
        })
    }

    /// Removes an HTTP-invoked registration (the `http_functions` entry and
    /// the function) only if `worker_id` still owns it, while holding the
    /// owner entry, as [`Self::release_function_if_owner`] does; ownership
    /// itself is kept. Returns whether it removed. Without the module, the
    /// function is removed from the engine directly.
    fn remove_external_function_if_owner(
        &self,
        worker_id: &Uuid,
        namespace: &str,
        function_id: &str,
        http_module: Option<&HttpFunctionsWorker>,
    ) -> bool {
        match self
            .function_owners
            .entry((namespace.to_string(), function_id.to_string()))
        {
            dashmap::mapref::entry::Entry::Occupied(entry) if entry.get().0 == *worker_id => {
                self.publication_ids.remove(entry.key());
                self.fx_graphs.disconnect(namespace, function_id, worker_id);
                match http_module {
                    Some(module) => {
                        module
                            .http_functions()
                            .remove(&(namespace.to_string(), function_id.to_string()));
                        self.remove_function(namespace, function_id);
                    }
                    None => self.remove_function_from_engine(namespace, function_id),
                }
                self.record_release(worker_id, namespace, function_id);
                true
            }
            _ => false,
        }
    }

    /// External-function variant of `release_function_if_owner`. Caller is
    /// responsible for unregistering from `http_functions` and the service
    /// registry on success — this helper only releases the owner index.
    ///
    /// The CAS predicate matches on the OWNER, not the kind: once a restart that
    /// changes invocation kind has overwritten the entry with the new worker's
    /// `(new_id, new_kind)`, this old-kind release finds `owner != worker_id`
    /// and leaves the new registration intact.
    fn release_external_function_if_owner(
        &self,
        worker_id: &Uuid,
        namespace: &str,
        function_id: &str,
    ) -> bool {
        self.function_owners
            .remove_if(
                &(namespace.to_string(), function_id.to_string()),
                |key, (owner, _kind)| {
                    if owner != worker_id {
                        return false;
                    }
                    self.publication_ids.remove(key);
                    self.fx_graphs.disconnect(namespace, function_id, owner);
                    true
                },
            )
            .is_some()
    }
}

impl EngineTrait for Engine {
    /// Internal call path used by hooks and middleware — not direct user
    /// invocations over WebSocket. We intentionally skip
    /// `mark_user_function_invoked` here because this path serves engine
    /// orchestration; the heartbeat should only count actual user-initiated
    /// invocations arriving via `remember_invocation` and not things the engine
    /// can fire itself without user involvement, such as cron.
    ///
    /// `namespace` is the namespace the target function is resolved in. Hooks
    /// and middleware pass [`DEFAULT_NAMESPACE`] (via `call_with_metadata`).
    async fn call_with_metadata_ns(
        &self,
        cause: Cause,
        namespace: &str,
        function_id: &str,
        input: impl Serialize + Send,
        metadata: Option<Value>,
    ) -> Result<Option<Value>, ErrorBody> {
        let input = serde_json::to_value(input).map_err(|e| ErrorBody {
            code: "serialization_error".into(),
            message: e.to_string(),
            stacktrace: None,
            details: None,
        })?;
        self.call_value_with_metadata_ns(
            cause,
            namespace,
            function_id,
            input,
            metadata.map(Arc::new),
        )
        .await
    }

    fn register_function_ns(
        &self,
        namespace: &str,
        request: RegisterFunctionRequest,
        handler: Box<dyn FunctionHandler + Send + Sync>,
    ) {
        self.register_function_with_effects(namespace, request, handler, None);
    }

    fn register_function_handler_ns<H, F>(
        &self,
        namespace: &str,
        request: RegisterFunctionRequest,
        handler: Handler<H>,
    ) where
        H: HandlerFn<F>,
        F: Future<Output = HandlerOutput> + Send + 'static,
    {
        // Capture the transport at publication: a later replacement must not
        // change whether this particular callback can carry a delivery context.
        let external = fx_graph::PUBLICATION
            .try_with(|p| {
                p.kind == InvocationKind::External
                    && p.namespace == namespace
                    && p.function_id == request.function_id
            })
            .unwrap_or(false);
        let handler_arc: Arc<H> = Arc::new(handler.f);

        let function = Function {
            handler: Arc::new(move |id, input, _session, _metadata| {
                if external
                    && crate::observer::InvocationCtx::current()
                        .is_some_and(|ctx| ctx.fx_delivery().is_some())
                {
                    crate::invocation::mark_fx_delivery_denied(id);
                    return Box::pin(async { FunctionResult::Failure(restricted_http_refusal()) });
                }
                let handler = handler_arc.clone();
                Box::pin(async move { handler(input).await })
            }),
            encoded_handler: None,
            _function_id: request.function_id.clone(),
            _description: request.description,
            request_format: request.request_format,
            response_format: request.response_format,
            metadata: request.metadata,
            effects: None,
        };

        self.functions
            .register_function_ns(namespace, request.function_id, function);
    }

    fn register_function_handler_with_session<H, F>(
        &self,
        request: RegisterFunctionRequest,
        handler: SessionHandler<H>,
    ) where
        H: SessionHandlerFn<F>,
        F: Future<Output = HandlerOutput> + Send + 'static,
    {
        let handler_arc: Arc<H> = Arc::new(handler.f);

        let function = Function {
            handler: Arc::new(move |_id, input, session, _metadata| {
                let handler = handler_arc.clone();
                let session = session.clone();
                Box::pin(async move { handler(input, session).await })
            }),
            encoded_handler: None,
            _function_id: request.function_id.clone(),
            _description: request.description,
            request_format: request.request_format,
            response_format: request.response_format,
            metadata: request.metadata,
            effects: None,
        };

        self.functions
            .register_function(request.function_id, function);
    }
}

fn payload_too_large_error(size: usize, limit: usize, requires_upgrade: bool) -> ErrorBody {
    let remediation = if requires_upgrade {
        " It did not declare large-messages.v1 (SDK 0.25.0 or later), and the version it reports is older than 0.24.5 or unknown. Upgrade the target worker SDK to 0.25.0 or later, or use streams: https://iii.dev/docs/creating-workers/streaming#payload-size"
    } else {
        " Use streams for larger payloads: https://iii.dev/docs/creating-workers/streaming#payload-size"
    };
    ErrorBody::new(
        "payload_too_large",
        format!(
            "Serialized JSON envelope is {size} bytes; target worker accepts up to {limit} bytes.{remediation}"
        ),
    )
}

/// The answer to a worker message over the engine's inbound limit.
fn inbound_payload_too_large_error(size: u64, limit: usize) -> ErrorBody {
    ErrorBody::new(
        "payload_too_large",
        format!(
            "Serialized JSON envelope is {size} bytes; the engine reads up to {limit} bytes from a worker. Use streams for larger payloads: https://iii.dev/docs/creating-workers/streaming#payload-size"
        ),
    )
}

/// At most the first 128 bytes of `value`: fields recovered from a dropped
/// message are whatever the worker sent.
fn log_excerpt(value: &str) -> &str {
    let mut end = value.len().min(128);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// How often a connection logs the messages over the inbound limit it sends.
const OVERSIZED_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Rate limit for the warning about a connection's oversized messages: the
/// first is logged, then at most one per [`OVERSIZED_WARN_INTERVAL`], with the
/// number left out since the last one.
#[derive(Default)]
struct OversizedWarnings {
    next_at: Option<tokio::time::Instant>,
    suppressed: u64,
}

impl OversizedWarnings {
    /// `Some(suppressed)` when this message is to be logged.
    fn admit(&mut self) -> Option<u64> {
        let now = tokio::time::Instant::now();
        if self.next_at.is_some_and(|next_at| now < next_at) {
            self.suppressed += 1;
            return None;
        }
        self.next_at = Some(now + OVERSIZED_WARN_INTERVAL);
        Some(std::mem::take(&mut self.suppressed))
    }
}

fn protocol_message_type(message: &Message) -> &'static str {
    match message {
        Message::InvokeFunction { .. } => "InvokeFunction",
        Message::InvocationResult { .. } => "InvocationResult",
        Message::RegisterFunction { .. } => "RegisterFunction",
        Message::RegisterService { .. } => "RegisterService",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    mod error_details;
    mod fx_graph;

    mod fx_admission {
        use std::{net::SocketAddr, sync::Arc, time::Duration};

        use axum::{
            Router,
            extract::ConnectInfo,
            http::{HeaderMap, Uri},
            routing::get,
        };
        use futures_util::{SinkExt, StreamExt};
        use serde_json::{Value, json};
        use tokio::{
            io::AsyncWriteExt,
            net::{TcpListener, TcpStream},
            sync::{mpsc, watch},
            time::{sleep, timeout},
        };
        use tokio_tungstenite::{
            MaybeTlsStream, WebSocketStream, tungstenite::Message as WsMessage,
        };
        use uuid::Uuid;

        use crate::{
            engine::Engine,
            protocol::DEFAULT_NAMESPACE,
            worker_connections::WorkerConnection,
            workers::{
                engine_fn::EngineFunctionsWorker,
                observability::metrics::ensure_default_meter,
                traits::Worker,
                worker::{
                    WorkerManagerConfig, WorkerNameConflict, worker_socket::WorkerSocketUpgrade,
                },
            },
        };

        const DEADLINE: Duration = Duration::from_secs(3);

        struct Peer {
            ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
            worker: WorkerConnection,
            shutdown: watch::Sender<bool>,
            finished: mpsc::Receiver<anyhow::Result<()>>,
            listener: tokio::task::AbortHandle,
        }

        impl Drop for Peer {
            fn drop(&mut self) {
                self.listener.abort();
            }
        }

        impl Peer {
            async fn connect(engine: &Engine) -> Self {
                Self::connect_with_conflict(engine, WorkerNameConflict::Wait).await
            }

            async fn connect_with_conflict(
                engine: &Engine,
                worker_name_conflict: WorkerNameConflict,
            ) -> Self {
                // Use the real upgrade and socket handler without starting the
                // worker manager (which writes a process marker under ~/.iii).
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let (shutdown, shutdown_rx) = watch::channel(false);
                let (done, finished) = mpsc::channel(1);
                let handler_engine = engine.clone();
                let app = Router::new().route(
                    "/",
                    get(
                        move |ws: WorkerSocketUpgrade,
                              ConnectInfo(peer): ConnectInfo<SocketAddr>,
                              uri: Uri,
                              headers: HeaderMap| {
                            let engine = handler_engine.clone();
                            let shutdown = shutdown_rx.clone();
                            let done = done.clone();
                            async move {
                                ws.on_upgrade(move |socket| async move {
                                    let result = engine
                                        .handle_worker(
                                            socket,
                                            peer,
                                            uri,
                                            headers,
                                            Arc::new(WorkerManagerConfig {
                                                worker_name_conflict,
                                                idle_timeout_ms: 0,
                                                ..Default::default()
                                            }),
                                            shutdown,
                                        )
                                        .await;
                                    let _ = done.send(result).await;
                                })
                            }
                        },
                    ),
                );
                let server = tokio::spawn(async move {
                    axum::serve(
                        listener,
                        app.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .await
                    .unwrap();
                });
                let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/"))
                    .await
                    .unwrap();
                let welcome = timeout(DEADLINE, ws.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let welcome: Value = serde_json::from_str(welcome.to_text().unwrap()).unwrap();
                assert_eq!(welcome["type"], "workerregistered");
                let id: Uuid = welcome["worker_id"].as_str().unwrap().parse().unwrap();
                Self {
                    ws,
                    worker: engine.worker_registry.get_worker(&id).unwrap(),
                    shutdown,
                    finished,
                    listener: server.abort_handle(),
                }
            }

            async fn send(&mut self, frame: Value) {
                self.ws
                    .send(WsMessage::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }

            async fn pong(&mut self) {
                let ping = WsMessage::Ping(b"after-registration".to_vec().into());
                self.ws.send(ping.clone()).await.unwrap();
                assert_eq!(
                    timeout(DEADLINE, self.ws.next())
                        .await
                        .expect("ping answered during admission")
                        .unwrap()
                        .unwrap(),
                    WsMessage::Pong(ping.into_data()),
                );
            }

            async fn finished(&mut self) -> anyhow::Result<()> {
                timeout(DEADLINE, self.finished.recv())
                    .await
                    .expect("socket handler must exit without waiting for the name holder")
                    .unwrap()
            }

            async fn assert_socket_closed(&mut self) {
                let frame = timeout(DEADLINE, self.ws.next())
                    .await
                    .expect("socket must close");
                assert!(
                    matches!(frame, None | Some(Err(_)) | Some(Ok(WsMessage::Close(_)))),
                    "{frame:?}"
                );
            }
        }

        async fn engine() -> Engine {
            ensure_default_meter();
            let engine = Arc::new(Engine::new());
            engine.set_registration_namespace_grace_ms(60_000);
            EngineFunctionsWorker::create(engine.clone(), None)
                .await
                .unwrap()
                .register_functions(engine.clone());
            (*engine).clone()
        }

        fn announcement(name: &str, fx: Option<Value>) -> Value {
            let mut data = json!({"name": name, "runtime": "test"});
            if let Some(fx) = fx {
                data["fx"] = fx;
            }
            json!({"type":"invokefunction", "function_id":"engine::workers::register", "action":{"type":"void"}, "data":data})
        }

        fn read_only() -> Value {
            json!({"allowed_effects":[{"name":"read-only", "grade":"declared", "effects":{"read":"all", "connects":"all"}}]})
        }

        async fn until(mut condition: impl FnMut() -> bool) {
            timeout(DEADLINE, async {
                while !condition() {
                    sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("engine state did not reach the expected condition");
        }

        async fn holder(engine: &Engine) -> Peer {
            let mut peer = Peer::connect(engine).await;
            peer.send(announcement("support", None)).await;
            until(|| {
                engine
                    .worker_registry
                    .get_worker_name(&peer.worker.id)
                    .as_deref()
                    == Some("support")
            })
            .await;
            peer
        }

        fn frame(frame: Value) -> WsMessage {
            WsMessage::Text(frame.to_string().into())
        }

        /// A peer that does not read its answers stops its own drain.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_peer_that_reads_nothing_is_closed_at_the_limit_of_its_drain() {
            let engine = engine().await;
            let mut peer = Peer::connect_with_conflict(&engine, WorkerNameConflict::Reject).await;
            // Each one gets a refusal with its id.
            let long = "x".repeat(6000);
            for n in 0..4000 {
                let id = format!("sandbox::{n}{long}");
                let refused = json!({"type":"registerfunction", "id":id});
                peer.ws.feed(frame(refused)).await.unwrap();
            }
            peer.send(announcement("busy", None)).await;
            let id = peer.worker.id;
            until(|| {
                matches!(
                    engine.namespace_states.get(&id).as_deref(),
                    Some(super::super::NamespaceState::Draining(..))
                )
            })
            .await;

            let Peer { ws, finished, .. } = &mut peer;
            let flood = async {
                for n in 0..=super::super::MAX_DRAINING_REGISTRATIONS {
                    let message = json!({"type":"unregisterfunction", "id":format!("s{n}")});
                    if ws.feed(frame(message)).await.is_err() {
                        return;
                    }
                }
                let _ = ws.flush().await;
            };
            let closed = timeout(Duration::from_secs(30), async {
                tokio::join!(flood, finished.recv()).1
            });
            closed.await.expect("the connection ends").unwrap().unwrap();
            assert!(engine.worker_registry.get_worker(&id).is_none());
            assert!(engine.namespace_states.get(&id).is_none());
        }

        /// A large worker sends its registrations right after its announcement.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn nine_thousand_registrations_after_the_announcement_are_admitted() {
            let engine = engine().await;
            let mut peer = Peer::connect(&engine).await;
            peer.send(announcement("large", None)).await;
            for n in 0..9_000 {
                let message = json!({"type":"registerfunction", "id":format!("large::{n}")});
                peer.ws.feed(frame(message)).await.unwrap();
            }
            peer.ws.flush().await.unwrap();
            timeout(Duration::from_secs(30), async {
                while engine.functions.get("default", "large::8999").is_none() {
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("all of them are registered");
            assert!(engine.worker_registry.get_worker(&peer.worker.id).is_some());
        }

        #[tokio::test]
        async fn effect_set_name_conflict_flushes_rejection_and_close_before_cleanup() {
            let engine = engine().await;
            let mut holder = holder(&engine).await;
            let function_id = "support::run";
            holder
                .send(json!({"type":"registerfunction", "id":function_id}))
                .await;
            until(|| {
                engine
                    .functions
                    .get(DEFAULT_NAMESPACE, function_id)
                    .is_some()
            })
            .await;

            let mut rejected =
                Peer::connect_with_conflict(&engine, WorkerNameConflict::Reject).await;
            let call = json!({"type":"invokefunction", "function_id":function_id, "data":{}, "invocation_id":Uuid::new_v4()});
            for frame in [announcement("support", Some(read_only())), call] {
                rejected
                    .ws
                    .feed(WsMessage::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }
            rejected.ws.flush().await.unwrap();

            let reason = timeout(DEADLINE, rejected.ws.next())
                .await
                .expect("rejection did not reach the peer")
                .unwrap()
                .unwrap();
            let reason: Value = serde_json::from_str(reason.to_text().unwrap()).unwrap();
            assert_eq!(reason["type"], "registrationrejected");
            assert_eq!(reason["code"], crate::protocol::WORKER_NAMESPACE_CONFLICT);
            assert_eq!(reason["namespace"], DEFAULT_NAMESPACE);
            assert_eq!(reason["worker_name"], "support");
            assert_eq!(reason["owner_worker_id"], holder.worker.id.to_string());
            assert_eq!(
                timeout(DEADLINE, rejected.ws.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
                WsMessage::Close(None),
            );
            // Do not flush the client's automatic Close reply: cleanup must not
            // require a peer to acknowledge the server's Close.
            assert_eq!(
                rejected.finished().await.unwrap_err().to_string(),
                "FX worker announcement did not install its limit"
            );
            assert!(*rejected.worker.cleanup_done.borrow());
            assert!(
                engine
                    .worker_registry
                    .get_worker(&rejected.worker.id)
                    .is_none()
            );
            assert!(rejected.worker.fx_scope.current.load().is_none());
            assert_eq!(
                engine
                    .worker_name_owners
                    .get(&(DEFAULT_NAMESPACE.to_string(), "support".to_string()))
                    .map(|id| *id),
                Some(holder.worker.id)
            );
            assert!(
                engine
                    .functions
                    .get(DEFAULT_NAMESPACE, function_id)
                    .is_some()
            );
            holder.pong().await;
        }

        #[tokio::test(start_paused = true)]
        async fn terminal_rejection_waits_for_flush_but_not_past_its_deadline() {
            use super::super::{NamespaceConflict, Outbound, REGISTRATION_REJECTION_WRITE_TIMEOUT};
            use tokio::time::Instant;

            let engine = engine().await;
            for outcome in ["flush", "failure", "timeout"] {
                let (tx, mut rx) = mpsc::channel(2);
                let worker = WorkerConnection::new(tx);
                let writer = tokio::spawn(async {});
                worker.writer.set(writer.abort_handle()).unwrap();
                engine.worker_registry.register_worker(worker.clone());
                let started = Instant::now();
                let mut reject = std::pin::pin!(engine.reject_worker_registration(
                    worker.id,
                    NamespaceConflict {
                        namespace: DEFAULT_NAMESPACE.to_string(),
                        name: "support".to_string(),
                        owner_worker_id: Uuid::new_v4().to_string(),
                    },
                ));
                assert!(
                    futures_util::poll!(&mut reject).is_pending(),
                    "queueing is not flushing"
                );
                let Outbound::RegistrationRejection { flushed, .. } = rx.try_recv().unwrap() else {
                    panic!("expected terminal rejection");
                };
                match outcome {
                    "flush" => {
                        flushed.send(()).unwrap();
                        assert!(futures_util::poll!(&mut reject).is_ready());
                    }
                    "failure" => {
                        drop(flushed);
                        assert!(futures_util::poll!(&mut reject).is_ready());
                    }
                    "timeout" => {
                        timeout(DEADLINE, reject).await.unwrap();
                        assert!(started.elapsed() >= REGISTRATION_REJECTION_WRITE_TIMEOUT);
                        assert!(flushed.is_closed());
                    }
                    _ => unreachable!(),
                }
            }
        }

        #[tokio::test]
        async fn invalid_fx_on_a_registered_socket_runs_normal_cleanup() {
            let engine = engine().await;
            // Invalid effect sets explicitly evict; malformed builtin parameters
            // also exercise an error without the builtin calling end_session.
            for (binary, malformed_params) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let mut peer = holder(&engine).await;
                let id = peer.worker.id;
                peer.send(json!({"type":"registerfunction", "id":"support::run"}))
                    .await;
                until(|| {
                    engine
                        .functions
                        .get(DEFAULT_NAMESPACE, "support::run")
                        .is_some()
                })
                .await;
                let mut invalid = announcement("support", Some(json!({"allowed_effects":[]})));
                if malformed_params {
                    invalid["data"]["name"] = json!(123);
                }
                let wire = invalid.to_string();
                let message = if binary {
                    WsMessage::Binary(wire.into_bytes().into())
                } else {
                    WsMessage::Text(wire.into())
                };
                peer.ws.send(message).await.unwrap();
                let result = peer.finished().await;
                if malformed_params {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        "FX worker announcement did not install its limit"
                    );
                }
                peer.assert_socket_closed().await;
                assert!(*peer.worker.cleanup_done.borrow());
                assert!(engine.worker_registry.get_worker(&id).is_none());
                assert!(
                    engine
                        .functions
                        .get(DEFAULT_NAMESPACE, "support::run")
                        .is_none()
                );
                assert!(
                    !engine
                        .worker_name_owners
                        .contains_key(&(DEFAULT_NAMESPACE.to_string(), "support".to_string()))
                );
            }
        }

        #[tokio::test]
        async fn name_wait_defers_the_next_call_and_observer_until_scope_publication() {
            let engine = engine().await;
            let mut holder = holder(&engine).await;
            let mut orders = Peer::connect(&engine).await;
            orders.send(announcement("orders", None)).await;
            for (id, kind) in [("orders::get", "read"), ("orders::create", "write")] {
                orders.send(json!({"type":"registerfunction", "id":id, "effects":{"grade":"confirmed","earned_by":{"tool":"test","method":"compiled","gaps":[]}, "list":[{"kind":kind, "name":"orders:Orders"}]}})).await;
                until(|| engine.functions.get(DEFAULT_NAMESPACE, id).is_some()).await;
            }
            let mut waiter = Peer::connect(&engine).await;
            waiter
                .send(announcement("support", Some(read_only())))
                .await;
            let invocation_id = Uuid::new_v4().to_string();
            waiter.send(json!({"type":"invokefunction", "function_id":"orders::create", "data":{}, "invocation_id":invocation_id})).await;
            waiter.send(json!({"type":"observe", "id":"staged-observer", "source":{"function_id":"orders::get"}, "target":{"function_id":"orders::create"}})).await;
            // The Pong follows both data frames even though the holder has not
            // released its name. Neither frame may have been dispatched.
            waiter.pong().await;
            assert!(engine.observers.get("staged-observer").is_none());
            assert!(waiter.worker.fx_scope.current.load().is_none());
            holder.ws.send(WsMessage::Close(None)).await.unwrap();
            holder.finished().await.unwrap();

            let mut saw_call = false;
            let mut saw_observer = false;
            timeout(DEADLINE, async {
                while !(saw_call && saw_observer) {
                    let frame = waiter.ws.next().await.unwrap().unwrap();
                    let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    match frame["type"].as_str() {
                        Some("invocationresult") if frame["invocation_id"] == invocation_id => {
                            assert_eq!(frame["error"]["code"], "FX_DENIED", "{frame}");
                            saw_call = true;
                        }
                        Some("observeresult") if frame["id"] == "staged-observer" => {
                            assert_eq!(frame["error"]["code"], "FX_DENIED", "{frame}");
                            saw_observer = true;
                        }
                        _ => panic!("unexpected frame: {frame}"),
                    }
                }
            })
            .await
            .expect("the staged call and observe both complete under the installed effect set");
        }

        #[tokio::test]
        async fn eviction_shutdown_close_and_eof_retire_a_waiter_before_the_holder_leaves() {
            let engine = engine().await;
            let holder = holder(&engine).await;
            for stop in ["evict", "shutdown", "close", "eof"] {
                let mut waiter = Peer::connect(&engine).await;
                waiter
                    .send(announcement("support", Some(read_only())))
                    .await;
                let id = waiter.worker.id;
                // Registration canceled its grace timer and cannot get past
                // the name claim while this holder is present.
                until(|| !engine.namespace_grace_tasks.contains_key(&id)).await;
                assert!(waiter.worker.fx_scope.current.load().is_none());
                match stop {
                    "evict" => waiter.worker.evict.notify_one(),
                    "shutdown" => waiter.shutdown.send(true).unwrap(),
                    "close" => waiter.ws.send(WsMessage::Close(None)).await.unwrap(),
                    "eof" => waiter.ws.get_mut().shutdown().await.unwrap(),
                    _ => unreachable!(),
                }
                waiter.assert_socket_closed().await;
                waiter.finished().await.unwrap();
                assert!(*waiter.worker.cleanup_done.borrow());
                assert!(engine.worker_registry.get_worker(&id).is_none());
                assert_eq!(
                    engine
                        .worker_registry
                        .get_worker_name(&holder.worker.id)
                        .as_deref(),
                    Some("support")
                );
            }
        }
    }

    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use serde::Serialize;
    use serde_json::json;
    use tokio::sync::mpsc;

    use crate::{
        config::SecurityConfig,
        function::FunctionResult,
        protocol::{DEFAULT_NAMESPACE, HttpInvocationRef, Message},
        worker_connections::WorkerConnection,
        workers::{
            http_functions::{HttpFunctionsWorker, config::HttpFunctionsConfig},
            observability::metrics::ensure_default_meter,
            traits::Worker,
        },
    };

    use super::{
        Engine, EngineTrait, Outbound, REGISTRATION_NAMESPACE_GRACE, payload_too_large_error,
        protocol_message_type,
    };

    fn make_request(function_id: &str) -> crate::engine::RegisterFunctionRequest {
        crate::engine::RegisterFunctionRequest {
            function_id: function_id.to_string(),
            description: Some(format!("test handler for {function_id}")),
            request_format: None,
            response_format: None,
            metadata: None,
        }
    }

    struct FailingSerialize;

    impl Serialize for FailingSerialize {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            Err(serde::ser::Error::custom("serialization exploded"))
        }
    }

    #[test]
    fn runtime_worker_registry_upserts_lists_and_removes() {
        let engine = Engine::new();
        engine.upsert_runtime_worker(crate::worker_connections::RuntimeWorkerInfo {
            id: "iii-state".to_string(),
            name: "iii-state".to_string(),
            description: None,
            worker_type: "iii-state".to_string(),
            connected_at: jiff::Timestamp::now(),
            function_ids: vec!["state::get".to_string()],
            internal: false,
        });

        let workers = engine.list_runtime_workers();
        assert_eq!(workers.len(), 1);
        assert_eq!(workers[0].id, "iii-state");

        engine.remove_runtime_worker("iii-state");
        assert!(engine.list_runtime_workers().is_empty());
    }

    #[tokio::test]
    async fn register_function_with_http_invocation_registers_and_cleans_up() {
        ensure_default_meter();
        let engine = Arc::new(Engine::new());

        let http_functions_config = HttpFunctionsConfig {
            security: SecurityConfig {
                require_https: false,
                block_private_ips: false,
                url_allowlist: vec!["*".to_string()],
            },
        };

        let http_functions_module = HttpFunctionsWorker::create(
            engine.clone(),
            Some(serde_json::to_value(&http_functions_config).expect("serialize config")),
        )
        .await
        .expect("create module");
        http_functions_module
            .initialize()
            .await
            .expect("initialize module");

        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let register_message = Message::RegisterFunction {
            publication_id: None,
            id: "external.my_lambda".to_string(),
            description: Some("external lambda".to_string()),
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: Some(HttpInvocationRef {
                url: "http://example.com/lambda".to_string(),
                method: crate::invocation::method::HttpMethod::Post,
                timeout_ms: Some(30000),
                headers: HashMap::new(),
                auth: None,
            }),
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };

        engine
            .router_msg(&worker, &register_message)
            .await
            .expect("register function");

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "external.my_lambda")
                .is_some()
        );
        assert!(worker.has_external_function_id("external.my_lambda").await);

        let http_module = engine
            .service_registry
            .get_service::<HttpFunctionsWorker>("http_functions")
            .expect("http_functions service registered");

        assert!(http_module.http_functions().contains_key(&(
            DEFAULT_NAMESPACE.to_string(),
            "external.my_lambda".to_string()
        )));

        engine.cleanup_worker(&worker).await;

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "external.my_lambda")
                .is_none()
        );

        assert!(!http_module.http_functions().contains_key(&(
            DEFAULT_NAMESPACE.to_string(),
            "external.my_lambda".to_string()
        )));
    }

    /// A function registered with `invocation` is called over HTTP: no
    /// connection answers it, so the engine evaluates its observers itself
    /// (decision 43), whatever the registering connection declared.
    #[tokio::test]
    async fn the_engine_evaluates_the_calls_of_an_http_invoked_function() {
        use crate::observer::events::test_support;
        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        let http_functions = HttpFunctionsWorker::create(
            engine.clone(),
            Some(
                serde_json::to_value(HttpFunctionsConfig {
                    security: SecurityConfig {
                        require_https: false,
                        block_private_ips: false,
                        url_allowlist: vec!["*".to_string()],
                    },
                })
                .expect("serialize config"),
            ),
        )
        .await
        .expect("create module");
        http_functions
            .initialize()
            .await
            .expect("initialize module");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let app = axum::Router::new().route(
            "/lambda",
            axum::routing::post(|| async { axum::Json(serde_json::json!({ "ok": true })) }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await });

        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        assert!(
            worker
                .features
                .set(&["observe.v1".to_string(), "observe.v2".to_string()])
        );
        engine.worker_registry.register_worker(worker.clone());
        engine
            .router_msg(
                &worker,
                &Message::RegisterFunction {
                    publication_id: None,
                    id: "external::lambda".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: Some(HttpInvocationRef {
                        url: format!("http://{address}/lambda"),
                        method: crate::invocation::method::HttpMethod::Post,
                        timeout_ms: Some(5_000),
                        headers: HashMap::new(),
                        auth: None,
                    }),
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("register function");

        let mut sink = test_support::capture(&engine, "test::sink");
        let _observing = test_support::observe_input(
            &engine,
            "obs-http",
            "external::lambda",
            "test::sink",
            Some(serde_json::json!({ "output.ok": { "$eq": true } })),
        )
        .await;
        let result = engine
            .call(
                crate::engine::Cause::unknown(),
                "external::lambda",
                serde_json::json!({ "n": 1 }),
            )
            .await
            .expect("the endpoint answers");
        assert_eq!(result, Some(serde_json::json!({ "ok": true })));
        assert_eq!(
            test_support::next(&mut sink).await,
            serde_json::json!({ "n": 1 }),
            "the engine matched its filter on the endpoint's answer"
        );
    }

    // ---------------------------------------------------------------
    // 1. router_msg tests for different message types
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn is_engine_owned_builtin_distinguishes_engine_from_worker() {
        use super::InvocationKind;
        ensure_default_meter();
        let engine = Engine::new();

        // Engine builtins never populate `function_owners`, so an `engine::*` id
        // with no owner entry is engine-owned and bypasses middleware.
        assert!(engine.is_engine_owned_builtin(DEFAULT_NAMESPACE, "engine::functions::list"));

        // A worker-registered `engine::foo` owns a `function_owners` entry, so it
        // must NOT bypass — the operator's middleware keeps intercepting it.
        engine.function_owners.insert(
            (DEFAULT_NAMESPACE.to_string(), "engine::foo".to_string()),
            (uuid::Uuid::new_v4(), InvocationKind::Regular),
        );
        assert!(!engine.is_engine_owned_builtin(DEFAULT_NAMESPACE, "engine::foo"));

        // Non-`engine::` ids are never engine-owned builtins.
        assert!(!engine.is_engine_owned_builtin(DEFAULT_NAMESPACE, "state::get"));
    }

    #[tokio::test]
    async fn test_router_msg_register_function() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let msg = Message::RegisterFunction {
            publication_id: None,
            id: "my_func".to_string(),
            description: Some("A test function".to_string()),
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };

        engine
            .router_msg(&worker, &msg)
            .await
            .expect("register function should succeed");

        // Function should be registered in the engine
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "my_func")
                .is_some(),
            "function should be registered"
        );

        // Worker should track the function id
        let function_ids = worker.get_regular_function_ids().await;
        assert!(
            function_ids.contains(&"my_func".to_string()),
            "worker should track the function id"
        );
    }

    /// An HTTP-invoked registration that fails leaves none of its options
    /// behind.
    #[tokio::test]
    async fn a_failed_http_invoked_registration_leaves_no_options() {
        ensure_default_meter();
        // No `http_functions` module: the HTTP-invoked registration fails.
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "registerfunction",
            "id": "ext::hook",
            "invocation": { "url": "http://127.0.0.1:9/hook" },
            "private": true
        }))
        .expect("registerfunction");
        engine.router_msg(&worker, &msg).await.expect("handled");
        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "ext::hook")
                .is_none()
        );
        assert!(
            engine
                .observers
                .function_entry(&(DEFAULT_NAMESPACE.to_string(), "ext::hook".to_string()))
                .is_none(),
            "its options went with it"
        );
        assert!(
            engine
                .observers
                .route(DEFAULT_NAMESPACE, "ext::hook", None)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn router_msg_register_function_uses_connection_namespace() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        // Drive the real mechanism rather than doctoring `worker.namespace`:
        // that field is never set on a connection the engine dispatches
        // against, so writing it would prove nothing about production.
        engine.begin_namespace_resolution(&worker);
        engine.resolve_connection_namespace(&worker, "orders").await;

        let msg = Message::RegisterFunction {
            publication_id: None,
            id: "svc::my_func".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };

        engine
            .router_msg(&worker, &msg)
            .await
            .expect("register function should succeed");

        assert!(
            engine.functions.get("orders", "svc::my_func").is_some(),
            "function must be registered in the connection's namespace"
        );
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "svc::my_func")
                .is_none(),
            "function must NOT leak into the default namespace"
        );
        assert!(
            engine.service_registry.get("orders", "svc").is_some(),
            "service must be registered in the same namespace as its function"
        );
    }

    /// `claim_worker_name` enforces one live name per namespace: a second live
    /// worker is refused, a re-claim by the incumbent is idempotent, and a name
    /// keyed to a worker no longer in the registry is taken over (restart).
    #[test]
    fn claim_worker_name_rejects_live_duplicate_and_takes_over_dead_owner() {
        ensure_default_meter();
        let engine = Engine::new();

        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let owner = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(owner.clone());

        engine
            .claim_worker_name("orders", owner.id, "state")
            .expect("first claim must succeed");

        // A different live worker cannot take a held name.
        let other = uuid::Uuid::new_v4();
        let conflict = engine
            .claim_worker_name("orders", other, "state")
            .expect_err("a second live worker must be rejected");
        assert_eq!(conflict.namespace, "orders");
        assert_eq!(conflict.name, "state");
        assert_eq!(conflict.owner_worker_id, owner.id.to_string());

        // The incumbent re-claiming its own name is idempotent.
        engine
            .claim_worker_name("orders", owner.id, "state")
            .expect("re-claim by the same worker must succeed");

        // A lease pointing at a worker that is not in the registry is taken over.
        let dead = uuid::Uuid::new_v4();
        engine
            .worker_name_owners
            .insert(("analytics".to_string(), "state".to_string()), dead);
        engine
            .claim_worker_name("analytics", uuid::Uuid::new_v4(), "state")
            .expect("a dead owner's name must be claimable (worker restart)");
    }

    /// A held name whose owner's connection is tearing down
    /// (`abort_namespace_resolution` ran) must not block a fresh claim, even
    /// though the owner is still present in the registry — the fast-restart
    /// window.
    #[tokio::test]
    async fn claim_worker_name_takes_over_a_tearing_down_owner() {
        ensure_default_meter();
        let engine = Engine::new();

        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let owner = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(owner.clone());
        engine.begin_namespace_resolution(&owner);
        engine.resolve_connection_namespace(&owner, "orders").await;
        engine
            .claim_worker_name("orders", owner.id, "state")
            .expect("owner claims the name");

        // While still live, the owner blocks a fresh claim.
        let restart = uuid::Uuid::new_v4();
        engine
            .claim_worker_name("orders", restart, "state")
            .expect_err("a live owner must block the claim");

        // Once its connection begins teardown, it must not block anymore.
        engine.abort_namespace_resolution(&owner);
        assert!(
            engine.worker_registry.workers.contains_key(&owner.id),
            "precondition: the owner is still in the registry, only tearing down"
        );
        engine
            .claim_worker_name("orders", restart, "state")
            .expect("a tearing-down owner must not block a restart");
    }

    /// With `worker_name_conflict: wait`, a held name is claimed once the
    /// holder's connection is cleaned up; a waiter whose own connection goes
    /// first gives up and leaves the lease alone. By default it is refused.
    #[tokio::test]
    async fn claim_worker_name_or_wait_follows_the_holder_and_the_waiter() {
        use crate::workers::worker::{
            WorkerManagerConfig, WorkerNameConflict, rbac_session::Session,
        };
        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        let connect = |conflict: WorkerNameConflict| {
            let (tx, _rx) = mpsc::channel::<Outbound>(8);
            let mut worker = WorkerConnection::new(tx);
            worker.session = Some(Arc::new(Session {
                engine: engine.clone(),
                config: Arc::new(WorkerManagerConfig {
                    worker_name_conflict: conflict,
                    ..WorkerManagerConfig::default()
                }),
                ip_address: "127.0.0.1".to_string(),
                session_id: uuid::Uuid::new_v4(),
                namespaces: Default::default(),
                allowed_functions: vec![],
                forbidden_functions: vec![],
                allow_function_registration: true,
                context: json!({}),
                function_registration_prefix: None,
                fx_seal: None,
                standing: Default::default(),
            }));
            engine.worker_registry.register_worker(worker.clone());
            worker
        };
        let claim = |worker: &WorkerConnection| {
            let (engine, id) = (engine.clone(), worker.id);
            tokio::spawn(async move {
                engine
                    .claim_worker_name_or_wait("orders", id, "state", None, &mut None)
                    .await
            })
        };
        let owner = |engine: &Engine| {
            *engine
                .worker_name_owners
                .get(&("orders".to_string(), "state".to_string()))
                .expect("a lease")
        };

        let holder = connect(WorkerNameConflict::Reject);
        engine
            .claim_worker_name("orders", holder.id, "state")
            .unwrap();
        let refused = connect(WorkerNameConflict::Reject);
        claim(&refused)
            .await
            .unwrap()
            .expect_err("refused by default");

        let waiter = connect(WorkerNameConflict::Wait);
        let waiting = claim(&waiter);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "waits while the holder is live");
        engine.cleanup_worker(&holder).await;
        waiting
            .await
            .unwrap()
            .expect("claims once the holder is gone");
        assert_eq!(owner(&engine), waiter.id);

        let late = connect(WorkerNameConflict::Wait);
        let waiting = claim(&late);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "waits while the new holder is live");
        engine.cleanup_worker(&late).await;
        waiting
            .await
            .unwrap()
            .expect_err("gives up when its own connection goes");
        assert_eq!(owner(&engine), waiter.id, "the holder keeps its lease");
    }

    /// A waiter whose connection began its cleanup while it waited does not
    /// keep the name it then claims: the cleanup may have released its leases
    /// already, so nothing would release this one.
    #[tokio::test]
    async fn a_waiter_tearing_down_leaves_no_lease_behind() {
        use crate::workers::worker::{
            WorkerManagerConfig, WorkerNameConflict, rbac_session::Session,
        };
        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        let connect = |conflict: WorkerNameConflict| {
            let (tx, _rx) = mpsc::channel::<Outbound>(8);
            let mut worker = WorkerConnection::new(tx);
            worker.session = Some(Arc::new(Session {
                engine: engine.clone(),
                config: Arc::new(WorkerManagerConfig {
                    worker_name_conflict: conflict,
                    ..WorkerManagerConfig::default()
                }),
                ip_address: "127.0.0.1".to_string(),
                session_id: uuid::Uuid::new_v4(),
                namespaces: Default::default(),
                allowed_functions: vec![],
                forbidden_functions: vec![],
                allow_function_registration: true,
                context: json!({}),
                function_registration_prefix: None,
                fx_seal: None,
                standing: Default::default(),
            }));
            engine.worker_registry.register_worker(worker.clone());
            worker
        };
        let holder = connect(WorkerNameConflict::Reject);
        engine
            .claim_worker_name("orders", holder.id, "state")
            .unwrap();
        let waiter = connect(WorkerNameConflict::Wait);
        let waiting = {
            let (engine, id) = (engine.clone(), waiter.id);
            tokio::spawn(async move {
                engine
                    .claim_worker_name_or_wait("orders", id, "state", None, &mut None)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Its cleanup has begun, and has not finished, when the name frees.
        waiter
            .cleanup_claimed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        engine.cleanup_worker(&holder).await;
        waiting
            .await
            .unwrap()
            .expect_err("a connection tearing down does not take the name");
        assert!(
            engine
                .worker_name_owners
                .get(&("orders".to_string(), "state".to_string()))
                .is_none(),
            "no lease left behind"
        );
    }

    /// On a `worker_name_conflict: wait` listener a connection queues at most
    /// `MAX_WAITING_REGISTRATION_BYTES`, in at most `MAX_WAITING_REGISTRATIONS`
    /// messages, before its namespace resolves: past that its queue goes, what
    /// follows is swallowed, and its session ends. On a
    /// `reject` listener the grace period bounds the queue instead.
    #[tokio::test]
    async fn a_waiting_connection_past_the_queue_limit_is_closed() {
        use super::{MAX_WAITING_REGISTRATION_BYTES, MAX_WAITING_REGISTRATIONS, NamespaceState};
        use crate::workers::worker::{
            WorkerManagerConfig, WorkerNameConflict, rbac_session::Session,
        };
        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        let connect = |conflict: WorkerNameConflict| {
            let (tx, _rx) = mpsc::channel::<Outbound>(8);
            let mut worker = WorkerConnection::new(tx);
            worker.session = Some(Arc::new(Session {
                engine: engine.clone(),
                config: Arc::new(WorkerManagerConfig {
                    worker_name_conflict: conflict,
                    ..WorkerManagerConfig::default()
                }),
                ip_address: "127.0.0.1".to_string(),
                session_id: uuid::Uuid::new_v4(),
                namespaces: Default::default(),
                allowed_functions: vec![],
                forbidden_functions: vec![],
                allow_function_registration: true,
                context: json!({}),
                function_registration_prefix: None,
                fx_seal: None,
                standing: Default::default(),
            }));
            engine.begin_namespace_resolution(&worker);
            worker
        };
        let mib: Message = serde_json::from_value(json!({
            "type": "registerfunction",
            "id": "svc::run",
            "description": "x".repeat(1 << 20),
        }))
        .unwrap();
        let state =
            |worker: &WorkerConnection| match engine.namespace_states.get(&worker.id).as_deref() {
                Some(NamespaceState::Pending(queue, _)) => Some(queue.len()),
                Some(NamespaceState::Aborted(_)) => None,
                _ => panic!("neither pending nor aborted"),
            };
        let fill = MAX_WAITING_REGISTRATION_BYTES >> 20;

        let waiter = connect(WorkerNameConflict::Wait);
        for _ in 0..fill - 1 {
            assert!(engine.buffer_until_namespace_known(&waiter, &mib));
        }
        assert_eq!(state(&waiter), Some(fill - 1), "queued below the limit");
        assert!(engine.buffer_until_namespace_known(&waiter, &mib));
        assert_eq!(state(&waiter), None, "the queue goes past the limit");
        assert!(
            engine.buffer_until_namespace_known(&waiter, &mib),
            "what follows is swallowed"
        );
        tokio::time::timeout(Duration::from_secs(1), waiter.evict.notified())
            .await
            .expect("the session is ended");

        let small: Message =
            serde_json::from_value(json!({ "type": "registerfunction", "id": "svc::run" }))
                .unwrap();
        let waiter = connect(WorkerNameConflict::Wait);
        for _ in 0..MAX_WAITING_REGISTRATIONS {
            assert!(engine.buffer_until_namespace_known(&waiter, &small));
        }
        assert_eq!(state(&waiter), Some(MAX_WAITING_REGISTRATIONS));
        assert!(engine.buffer_until_namespace_known(&waiter, &small));
        assert_eq!(state(&waiter), None, "one message more than the limit");
        tokio::time::timeout(Duration::from_secs(1), waiter.evict.notified())
            .await
            .expect("the session is ended");

        let rejecting = connect(WorkerNameConflict::Reject);
        for _ in 0..=fill {
            assert!(engine.buffer_until_namespace_known(&rejecting, &mib));
        }
        assert_eq!(state(&rejecting), Some(fill + 1), "no limit on `reject`");
    }

    /// What arrives during a drain has a limit of its own: the messages queued
    /// before the drain do not count, and one that is applied counts no more.
    /// Past it the connection ends as above, in the namespace of the drain.
    #[tokio::test]
    async fn a_connection_past_the_limit_of_a_running_drain_is_closed() {
        use super::{
            Arrivals, MAX_DRAINING_REGISTRATIONS, MAX_WAITING_REGISTRATION_BYTES, NamespaceState,
        };
        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        let register = |description: &str| -> Message {
            serde_json::from_value(json!({
                "type": "registerfunction",
                "id": "svc::run",
                "description": description,
            }))
            .unwrap()
        };
        let (small, mib) = (register(""), register(&"x".repeat(1 << 20)));
        let fill = (MAX_WAITING_REGISTRATION_BYTES >> 20) - 1;
        for (msg, limit) in [(&small, MAX_DRAINING_REGISTRATIONS), (&mib, fill)] {
            let (tx, _rx) = mpsc::channel::<Outbound>(8);
            let worker = WorkerConnection::new(tx);
            engine.begin_namespace_resolution(&worker);
            for _ in 0..=fill {
                assert!(engine.buffer_until_namespace_known(&worker, &mib));
            }
            assert!(engine.begin_draining(&worker, "orders", None));
            let arrived = |with: &dyn Fn(&mut Arrivals)| {
                let mut state = engine.namespace_states.get_mut(&worker.id).unwrap();
                let NamespaceState::Draining(_, _, arrivals) = &mut *state else {
                    panic!("not draining");
                };
                with(arrivals);
                arrivals.queue.len()
            };

            for _ in 0..limit {
                assert!(engine.buffer_until_namespace_known(&worker, msg));
            }
            assert_eq!(arrived(&|_| ()), limit);
            assert_eq!(arrived(&|arrivals| drop(arrivals.pop())), limit - 1);
            assert!(engine.buffer_until_namespace_known(&worker, msg));
            assert_eq!(arrived(&|_| ()), limit, "one was applied: room for one");

            assert!(engine.buffer_until_namespace_known(&worker, msg));
            assert!(matches!(
                engine.namespace_states.get(&worker.id).as_deref(),
                Some(NamespaceState::Aborted(namespace)) if namespace == "orders"
            ));
            tokio::time::timeout(Duration::from_secs(1), worker.evict.notified())
                .await
                .expect("the session is ended");
        }
    }

    #[tokio::test]
    async fn a_function_id_owned_via_one_invocation_path_blocks_the_other() {
        ensure_default_meter();
        let engine = Engine::new();

        let (tx_a, _rx_a) = mpsc::channel::<Outbound>(8);
        let a = WorkerConnection::new(tx_a);
        engine.worker_registry.register_worker(a.clone());
        let (tx_b, _rx_b) = mpsc::channel::<Outbound>(8);
        let b = WorkerConnection::new(tx_b);
        engine.worker_registry.register_worker(b.clone());

        // A owns the id as a REGULAR function.
        engine
            .claim_function("orders", a.id, "svc::f")
            .expect("A claims the regular function");

        // B tries to own the SAME (ns, id) as an HTTP-invocation function.
        // Different owner map, but the same registry entry would be
        // overwritten — so it must be rejected, not silently accepted.
        let conflict = engine
            .claim_external_function("orders", b.id, "svc::f")
            .expect_err("an id already owned via the regular path must block the external claim");
        assert_eq!(conflict.owner_worker_id, a.id.to_string());

        // ...and symmetrically.
        engine
            .claim_external_function("orders", b.id, "svc::g")
            .expect("B claims an external function");
        engine
            .claim_function("orders", a.id, "svc::g")
            .expect_err("an id already owned via the external path must block the regular claim");
    }

    /// The same worker re-registering the same id is idempotent, not a conflict:
    /// the `previous == worker_id` branch in `claim_in` re-claims instead of
    /// rejecting, so a hot-reload that re-exports a function keeps ownership and
    /// the registry's last-write-wins overwrite applies.
    #[tokio::test]
    async fn claim_function_is_idempotent_for_the_same_worker() {
        ensure_default_meter();
        let engine = Engine::new();

        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let a = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(a.clone());

        engine
            .claim_function("orders", a.id, "svc::f")
            .expect("first claim by A");
        // Same worker, same (namespace, id): must succeed, not conflict.
        engine
            .claim_function("orders", a.id, "svc::f")
            .expect("re-claim by the same worker must be idempotent, not rejected");

        let owner = engine
            .function_owners
            .get(&("orders".to_string(), "svc::f".to_string()))
            .map(|e| e.value().0);
        assert_eq!(owner, Some(a.id), "the same worker must still own the id");
    }

    #[tokio::test]
    async fn claim_function_takes_over_a_tearing_down_owner() {
        ensure_default_meter();
        let engine = Engine::new();

        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let owner = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(owner.clone());
        engine.begin_namespace_resolution(&owner);
        engine.resolve_connection_namespace(&owner, "orders").await;
        engine
            .claim_function("orders", owner.id, "state::get")
            .expect("owner claims the function");

        // While still live, the owner blocks a fresh claim of the same function.
        let restart = uuid::Uuid::new_v4();
        engine
            .claim_function("orders", restart, "state::get")
            .expect_err("a live owner must block the function claim");

        // Once its connection begins teardown, it must not block the restart's
        // functions any more than it blocks the restart's name.
        engine.abort_namespace_resolution(&owner);
        assert!(
            engine.worker_registry.workers.contains_key(&owner.id),
            "precondition: the owner is still in the registry, only tearing down"
        );
        engine
            .claim_function("orders", restart, "state::get")
            .expect("a tearing-down owner must not block a restart's function");
    }

    /// `cleanup_worker` releases the worker-name lease, reading the name back
    /// from the registry (the connection snapshot never carries it).
    #[tokio::test]
    async fn cleanup_worker_releases_the_name_lease() {
        ensure_default_meter();
        let engine = Engine::new();

        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());
        engine.worker_registry.update_worker_metadata(
            &worker.id,
            "node".to_string(),
            None,
            Some("state".to_string()),
            None,
            None,
            None,
            None,
            None,
            Some("orders".to_string()),
        );
        engine.begin_namespace_resolution(&worker);
        engine.resolve_connection_namespace(&worker, "orders").await;
        engine
            .claim_worker_name("orders", worker.id, "state")
            .expect("claim the name");

        assert!(
            engine
                .worker_name_owners
                .contains_key(&("orders".to_string(), "state".to_string())),
            "precondition: the name lease is held"
        );

        engine.cleanup_worker(&worker).await;

        assert!(
            !engine
                .worker_name_owners
                .contains_key(&("orders".to_string(), "state".to_string())),
            "cleanup_worker must release the name lease"
        );
    }

    /// A channel made through `engine::channels::create` belongs to the calling
    /// connection: its teardown releases the channel (aborting a reader still
    /// waiting on it) and leaves other connections' channels alone.
    #[tokio::test]
    async fn cleanup_worker_releases_channels_the_worker_created() {
        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        crate::workers::engine_fn::EngineFunctionsWorker::new(engine.clone())
            .register_functions(engine.clone());

        async fn create_channel(
            engine: &Engine,
            worker: &WorkerConnection,
            rx: &mut mpsc::Receiver<Outbound>,
        ) -> (String, String) {
            let invoke = Message::InvokeFunction {
                publication_id: None,
                fx_context: None,
                invocation_id: Some(uuid::Uuid::new_v4()),
                function_id: "engine::channels::create".to_string(),
                data: json!({}),
                traceparent: None,
                baggage: None,
                action: None,
                metadata: None,
                namespace: None,
                caller: None,
                observe_depth: None,
                activation: None,
            };
            engine.router_msg(worker, &invoke).await.expect("invoke");
            match tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("timed out waiting for the channel")
                .expect("channel open")
            {
                Outbound::Protocol(Message::InvocationResult {
                    result: Some(result),
                    ..
                }) => (
                    result["reader"]["channel_id"].as_str().unwrap().to_string(),
                    result["reader"]["access_key"].as_str().unwrap().to_string(),
                ),
                other => panic!("expected InvocationResult, got {other:?}"),
            }
        }

        let (tx, mut owner_rx) = mpsc::channel::<Outbound>(8);
        let owner = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(owner.clone());
        let (tx, mut other_rx) = mpsc::channel::<Outbound>(8);
        let other = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(other.clone());

        let (owned_id, owned_key) = create_channel(&engine, &owner, &mut owner_rx).await;
        let (kept_id, kept_key) = create_channel(&engine, &other, &mut other_rx).await;
        let mut waiting_reader = engine
            .channel_manager
            .take_receiver(&owned_id, &owned_key)
            .await
            .expect("reader attaches");

        engine.cleanup_worker(&owner).await;

        assert!(
            engine
                .channel_manager
                .get_channel(&owned_id, &owned_key)
                .is_none(),
            "the creator's channel must go with its connection"
        );
        let ended = tokio::time::timeout(Duration::from_secs(1), waiting_reader.recv())
            .await
            .expect("a reader must not keep waiting for a writer that can no longer attach");
        // The owner may have been the writer: its reader must not see a clean end.
        assert!(
            matches!(
                ended,
                Some(crate::workers::worker::channels::ChannelItem::Abort(_))
            ),
            "expected an abort, got {ended:?}"
        );
        assert!(waiting_reader.recv().await.is_none());
        assert!(
            engine
                .channel_manager
                .get_channel(&kept_id, &kept_key)
                .is_some(),
            "another connection's channel must survive"
        );
    }

    /// The removal path must find what the registration path wrote. Before the
    /// write path agreed on a namespace, this leaked the function permanently.
    #[tokio::test]
    async fn router_msg_unregister_function_in_namespace_removes_it() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        // See `router_msg_register_function_uses_connection_namespace`: the
        // namespace must reach the connection the way production delivers it.
        engine.begin_namespace_resolution(&worker);
        engine.resolve_connection_namespace(&worker, "orders").await;

        engine
            .router_msg(
                &worker,
                &Message::RegisterFunction {
                    publication_id: None,
                    id: "svc::my_func".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: None,
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("register should succeed");
        assert!(engine.functions.get("orders", "svc::my_func").is_some());

        engine
            .router_msg(
                &worker,
                &Message::UnregisterFunction {
                    id: "svc::my_func".to_string(),
                },
            )
            .await
            .expect("unregister should succeed");

        assert!(
            engine.functions.get("orders", "svc::my_func").is_none(),
            "function must be removed from the namespace it was registered in"
        );
    }

    #[tokio::test]
    async fn test_router_msg_unregister_function() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        // First register a function
        let register_msg = Message::RegisterFunction {
            publication_id: None,
            id: "removable_func".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };
        engine
            .router_msg(&worker, &register_msg)
            .await
            .expect("register should succeed");

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "removable_func")
                .is_some()
        );

        // Now unregister it
        let unregister_msg = Message::UnregisterFunction {
            id: "removable_func".to_string(),
        };
        engine
            .router_msg(&worker, &unregister_msg)
            .await
            .expect("unregister should succeed");

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "removable_func")
                .is_none(),
            "function should be removed after unregister"
        );

        let function_ids = worker.get_regular_function_ids().await;
        assert!(
            !function_ids.contains(&"removable_func".to_string()),
            "worker should no longer track the function id"
        );
    }

    /// Builds a session whose `function_registration_prefix` is set, with
    /// the rest of the fields at sensible defaults for register/unregister
    /// tests. Used by the prefix regression tests for iii-hq/iii#1508.
    fn session_with_prefix(prefix: &str) -> crate::workers::worker::rbac_session::Session {
        use crate::workers::worker::{WorkerManagerConfig, rbac_session::Session};
        use uuid::Uuid;
        Session {
            engine: Arc::new(Engine::new()),
            config: Arc::new(WorkerManagerConfig::default()),
            ip_address: "127.0.0.1".to_string(),
            session_id: Uuid::new_v4(),
            namespaces: Default::default(),
            allowed_functions: vec![],
            forbidden_functions: vec![],
            allow_function_registration: true,
            context: serde_json::json!({}),
            function_registration_prefix: Some(prefix.to_string()),
            fx_seal: None,
            standing: Default::default(),
        }
    }

    /// `engine::*` is reserved for infrastructure (which lives in `default`). A
    /// worker registering an `engine::*` id in another namespace is refused, so
    /// it cannot inherit the infra RBAC carve-out / middleware bypass keyed by
    /// bare id. In `default` the claim refuses the ids the engine hosts and
    /// `ENGINE_RESERVED_PREFIXES` the prefixes it serves, so an `engine::*` id
    /// the engine does not host is allowed there.
    #[tokio::test]
    async fn register_function_reserves_non_provider_engine_prefix_outside_default() {
        ensure_default_meter();
        let engine = Engine::new();

        // A worker resolved to a non-default namespace.
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());
        engine.begin_namespace_resolution(&worker);
        engine.resolve_connection_namespace(&worker, "orders").await;

        for function_id in ["engine::log::info", "engine::queue::custom"] {
            let reserved = Message::RegisterFunction {
                publication_id: None,
                id: function_id.to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
                invocation: None,
                args_format: None,
                private: false,
                observable: true,
                observe: None,
                effects: None,
            };
            engine
                .dispatch_msg(&worker, &reserved)
                .await
                .expect("dispatch");
            assert!(
                engine.functions.get("orders", function_id).is_none(),
                "reserved function {function_id} must not register outside default"
            );
        }

        // Queue providers are the narrow exception: enqueue dispatch and the
        // queue administration API resolve them in the project namespace.
        for function_id in super::NAMESPACE_SCOPED_QUEUE_FUNCTION_IDS {
            let queue_provider = Message::RegisterFunction {
                publication_id: None,
                id: (*function_id).to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
                invocation: None,
                args_format: None,
                private: false,
                observable: true,
                observe: None,
                effects: None,
            };
            engine
                .dispatch_msg(&worker, &queue_provider)
                .await
                .expect("dispatch queue provider");
            assert!(
                engine.functions.get("orders", function_id).is_some(),
                "queue provider {function_id} must register in a project namespace"
            );
        }

        // The same-shaped id in `default` is allowed.
        let (tx2, _rx2) = mpsc::channel::<Outbound>(8);
        let dflt = WorkerConnection::new(tx2);
        engine.worker_registry.register_worker(dflt.clone());
        engine.begin_namespace_resolution(&dflt);
        engine
            .resolve_connection_namespace(&dflt, DEFAULT_NAMESPACE)
            .await;
        let allowed = Message::RegisterFunction {
            publication_id: None,
            id: "engine::custom::probe".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };
        engine
            .dispatch_msg(&dflt, &allowed)
            .await
            .expect("dispatch");
        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "engine::custom::probe")
                .is_some(),
            "engine::* in default is allowed"
        );
    }

    /// `sandbox::*` belongs to the engine's sandbox router. In `default` the
    /// reserved list refuses the whole prefix, ids the router hosts or not,
    /// before the claim runs, so the registration is refused there with the
    /// engine's reservation as the owner, and stays allowed in a project
    /// namespace.
    #[tokio::test]
    async fn register_function_reserves_sandbox_prefix_in_default() {
        ensure_default_meter();
        let engine = Engine::new();
        engine.register_function_handler(
            crate::engine::RegisterFunctionRequest {
                description: Some("router".into()),
                ..make_request("sandbox::exec")
            },
            super::Handler::new(|_input| async { FunctionResult::Success(None) }),
        );

        let register = Message::RegisterFunction {
            publication_id: None,
            id: "sandbox::exec".to_string(),
            description: Some("worker".into()),
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };

        // A WS worker resolved to `default` cannot shadow the router.
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let dflt = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(dflt.clone());
        engine.begin_namespace_resolution(&dflt);
        engine
            .resolve_connection_namespace(&dflt, DEFAULT_NAMESPACE)
            .await;
        engine
            .dispatch_msg(&dflt, &register)
            .await
            .expect("dispatch");
        assert_eq!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "sandbox::exec")
                .unwrap()
                ._description
                .as_deref(),
            Some("router"),
            "the router's registration must survive the WS worker's"
        );
        let Some(Outbound::Protocol(Message::RegistrationRejected {
            code,
            function_id,
            owner_worker_id,
            ..
        })) = std::iter::from_fn(|| rx.try_recv().ok())
            .find(|o| matches!(o, Outbound::Protocol(Message::RegistrationRejected { .. })))
        else {
            panic!("a RegistrationRejected should be sent");
        };
        assert_eq!(code, crate::protocol::FUNCTION_NAMESPACE_CONFLICT);
        assert_eq!(function_id.as_deref(), Some("sandbox::exec"));
        assert_eq!(
            owner_worker_id, "engine (reserved prefix)",
            "the SDKs print the owner, so name the engine's reservation"
        );

        // Other namespaces stay open.
        let (tx2, _rx2) = mpsc::channel::<Outbound>(8);
        let orders = WorkerConnection::new(tx2);
        engine.worker_registry.register_worker(orders.clone());
        engine.begin_namespace_resolution(&orders);
        engine.resolve_connection_namespace(&orders, "orders").await;
        engine
            .dispatch_msg(&orders, &register)
            .await
            .expect("dispatch");
        assert!(engine.functions.get("orders", "sandbox::exec").is_some());
    }

    /// An id the engine registered has the engine as its host (v2 §7): a
    /// worker registering it in `default` is refused with
    /// `FUNCTION_NAMESPACE_CONFLICT`, naming no owner, and the engine's
    /// function and its options stay. Holds for every engine-hosted source
    /// and for a builtin.
    #[tokio::test]
    async fn a_worker_cannot_register_an_id_the_engine_hosts() {
        use crate::observer::events;
        ensure_default_meter();
        let engine = Engine::new();
        events::register_engine_event_sources(&engine);
        events::register_configuration_event_source(&engine);
        events::register_observability_event_sources(&engine);
        events::register_stream_event_sources(&engine);
        engine.register_function_handler(
            super::RegisterFunctionRequest {
                function_id: "engine::functions::list".to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
            super::Handler::new(|_: serde_json::Value| async move {
                FunctionResult::Success(Some(serde_json::json!({ "from": "engine" })))
            }),
        );
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());

        let sources = [
            events::ON_FUNCTIONS_CHANGED,
            events::ON_WORKERS_CHANGED,
            events::ON_OBSERVERS_CHANGED,
            events::CONFIGURATION_ON_UPDATED,
            events::OBSERVABILITY_ON_LOG,
            events::OBSERVABILITY_ON_SPAN,
            events::STREAM_ON_CHANGED,
            events::STREAM_ON_JOIN,
            events::STREAM_ON_LEAVE,
        ];
        for function_id in sources.iter().chain(&["engine::functions::list"]) {
            let shadow = Message::RegisterFunction {
                publication_id: None,
                id: function_id.to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
                invocation: None,
                args_format: None,
                private: false,
                observable: true,
                observe: None,
                effects: None,
            };
            engine.router_msg(&worker, &shadow).await.unwrap();
            let Message::RegistrationRejected {
                code,
                namespace,
                function_id: rejected,
                owner_worker_id,
                ..
            } = next_protocol_frame(&mut rx).await
            else {
                panic!("{function_id}: a rejection");
            };
            assert_eq!(
                code,
                crate::protocol::FUNCTION_NAMESPACE_CONFLICT,
                "{function_id}"
            );
            assert_eq!(namespace, DEFAULT_NAMESPACE);
            assert_eq!(rejected.as_deref(), Some(*function_id));
            assert!(owner_worker_id.is_empty(), "no worker owns {function_id}");
            assert!(
                !engine
                    .function_owners
                    .contains_key(&(DEFAULT_NAMESPACE.to_string(), function_id.to_string())),
                "{function_id}: the claim left no lease"
            );
            assert!(
                !worker
                    .get_regular_function_ids()
                    .await
                    .iter()
                    .any(|id| id == function_id),
                "{function_id}: not one of the worker's functions"
            );
        }

        for source in sources {
            assert!(
                engine.observers.options(DEFAULT_NAMESPACE, source).private,
                "{source} stays private"
            );
            assert_eq!(
                engine
                    .call(
                        crate::engine::Cause::unknown(),
                        source,
                        serde_json::json!({ "forged": true })
                    )
                    .await
                    .unwrap_err()
                    .code,
                crate::protocol::FORBIDDEN,
                "{source}: the engine's handler answers"
            );
        }
        assert_eq!(
            engine
                .call(
                    crate::engine::Cause::unknown(),
                    "engine::functions::list",
                    serde_json::json!({})
                )
                .await
                .unwrap(),
            Some(serde_json::json!({ "from": "engine" }))
        );

        // Its teardown leaves the engine's functions in place.
        engine.cleanup_worker(&worker).await;
        for function_id in sources.iter().chain(&["engine::functions::list"]) {
            assert!(
                engine
                    .functions
                    .get(DEFAULT_NAMESPACE, function_id)
                    .is_some(),
                "{function_id} survives the worker"
            );
        }
    }

    /// The reverse order: a worker registered a source id while no engine
    /// module hosted it (iii-stream off), and the engine module starts later
    /// (a config reload adds iii-stream). The engine hosts its sources: the
    /// worker loses the id (`registrationrejected`, naming no owner), and its
    /// teardown leaves the engine's source in place.
    #[tokio::test]
    async fn an_engine_source_registered_after_a_worker_took_its_id_is_the_engines() {
        use crate::observer::events;
        ensure_default_meter();
        let mut engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());
        let early = Message::RegisterFunction {
            publication_id: None,
            id: events::STREAM_ON_CHANGED.to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };
        engine.router_msg(&worker, &early).await.unwrap();
        let resume = Arc::new(tokio::sync::Notify::new());
        engine.pause_after_claim = Some((worker.id, resume.clone()));
        let mut pending = std::pin::pin!(engine.router_msg(&worker, &early));
        assert!(futures_util::poll!(&mut pending).is_pending());
        let key = (
            DEFAULT_NAMESPACE.to_string(),
            events::STREAM_ON_CHANGED.to_string(),
        );
        assert!(
            engine.function_owners.contains_key(&key),
            "the worker holds it"
        );

        events::register_stream_event_sources(&engine);
        resume.notify_one();
        pending.await.unwrap();
        assert!(
            !engine.function_owners.contains_key(&key),
            "the worker's lease is gone"
        );
        let Message::RegistrationRejected {
            code,
            function_id,
            owner_worker_id,
            ..
        } = next_protocol_frame(&mut rx).await
        else {
            panic!("a rejection");
        };
        assert_eq!(code, crate::protocol::FUNCTION_NAMESPACE_CONFLICT);
        assert_eq!(function_id.as_deref(), Some(events::STREAM_ON_CHANGED));
        assert!(owner_worker_id.is_empty(), "the engine hosts it");

        engine.cleanup_worker(&worker).await;
        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, events::STREAM_ON_CHANGED)
                .is_some(),
            "the engine's source survives the worker"
        );
        assert!(
            engine
                .fx_graphs
                .snapshot(DEFAULT_NAMESPACE)
                .unwrap()
                .is_hosted(&iii_fx_policy::FunctionId::new(events::STREAM_ON_CHANGED).unwrap())
        );
        assert_eq!(
            engine
                .call(
                    crate::engine::Cause::unknown(),
                    events::STREAM_ON_CHANGED,
                    serde_json::json!({ "forged": true })
                )
                .await
                .unwrap_err()
                .code,
            crate::protocol::FORBIDDEN,
            "the engine's handler answers"
        );
    }

    /// Regression: `function.unregister()` must honor
    /// `function_registration_prefix`. Before the fix, register prepended the
    /// prefix but unregister looked up the raw id, so the entry stayed in
    /// `engine.functions` forever (iii-hq/iii#1508).
    #[tokio::test]
    async fn test_router_msg_unregister_function_with_prefix() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::with_session(tx, session_with_prefix("test-prefix"));

        let register_msg = Message::RegisterFunction {
            publication_id: None,
            id: "removable_func".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };
        engine
            .router_msg(&worker, &register_msg)
            .await
            .expect("register should succeed");

        assert!(
            engine
                .functions
                .get(
                    crate::protocol::DEFAULT_NAMESPACE,
                    "test-prefix::removable_func"
                )
                .is_some(),
            "function should be stored under the prefixed id"
        );
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "removable_func")
                .is_none(),
            "raw (unprefixed) id must not be used as the storage key"
        );

        let unregister_msg = Message::UnregisterFunction {
            id: "removable_func".to_string(),
        };
        engine
            .router_msg(&worker, &unregister_msg)
            .await
            .expect("unregister should succeed");

        assert!(
            engine
                .functions
                .get(
                    crate::protocol::DEFAULT_NAMESPACE,
                    "test-prefix::removable_func"
                )
                .is_none(),
            "prefixed function must be removed after unregister (iii-hq/iii#1508)"
        );
        let function_ids = worker.get_regular_function_ids().await;
        assert!(
            !function_ids.contains(&"test-prefix::removable_func".to_string()),
            "worker should no longer track the prefixed function id"
        );
    }

    /// Regression: the external-function branch of `UnregisterFunction`
    /// touches `http_module.unregister_http_function` and
    /// `service_registry.remove_function_from_services`, which are distinct
    /// call-sites from the regular branch. Verify the prefix is applied
    /// there too (iii-hq/iii#1508).
    #[tokio::test]
    async fn test_router_msg_unregister_external_function_with_prefix() {
        ensure_default_meter();
        let engine = Arc::new(Engine::new());

        let http_functions_config = HttpFunctionsConfig {
            security: SecurityConfig {
                require_https: false,
                block_private_ips: false,
                url_allowlist: vec!["*".to_string()],
            },
        };
        let http_functions_module = HttpFunctionsWorker::create(
            engine.clone(),
            Some(serde_json::to_value(&http_functions_config).expect("serialize config")),
        )
        .await
        .expect("create module");
        http_functions_module
            .initialize()
            .await
            .expect("initialize module");

        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::with_session(tx, session_with_prefix("test-prefix"));

        let register_msg = Message::RegisterFunction {
            publication_id: None,
            id: "my_lambda".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: Some(HttpInvocationRef {
                url: "http://example.com/lambda".to_string(),
                method: crate::invocation::method::HttpMethod::Post,
                timeout_ms: Some(30000),
                headers: HashMap::new(),
                auth: None,
            }),
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };
        engine
            .router_msg(&worker, &register_msg)
            .await
            .expect("register external function should succeed");

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "test-prefix::my_lambda")
                .is_some()
        );
        assert!(
            worker
                .has_external_function_id("test-prefix::my_lambda")
                .await,
            "worker should track the prefixed external id"
        );
        let http_module = engine
            .service_registry
            .get_service::<HttpFunctionsWorker>("http_functions")
            .expect("http_functions service registered");
        assert!(
            http_module.http_functions().contains_key(&(
                DEFAULT_NAMESPACE.to_string(),
                "test-prefix::my_lambda".to_string()
            )),
            "http module should have the prefixed registration"
        );

        let unregister_msg = Message::UnregisterFunction {
            id: "my_lambda".to_string(),
        };
        engine
            .router_msg(&worker, &unregister_msg)
            .await
            .expect("unregister external function should succeed");

        assert!(
            !worker
                .has_external_function_id("test-prefix::my_lambda")
                .await,
            "worker must no longer track the prefixed external id"
        );
        assert!(
            !http_module.http_functions().contains_key(&(
                DEFAULT_NAMESPACE.to_string(),
                "test-prefix::my_lambda".to_string()
            )),
            "http module must drop the prefixed registration on unregister (iii-hq/iii#1508)"
        );
    }

    #[tokio::test]
    async fn test_router_msg_invoke_result() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let invocation_id = uuid::Uuid::new_v4();

        // Add the invocation to the worker so remove_invocation works
        worker.add_invocation(invocation_id).await;

        // Send an InvocationResult message without a matching invocation in the handler.
        // This exercises the "Did not find caller" branch but should still succeed.
        let msg = Message::InvocationResult {
            invocation_id,
            function_id: "some_func".to_string(),
            result: Some(serde_json::json!({"ok": true})),
            error: None,
            traceparent: None,
            baggage: None,
            matched: None,
            delivered: false,
        };

        engine
            .router_msg(&worker, &msg)
            .await
            .expect("invoke result should succeed");

        // The invocation should have been removed from the worker
        let invocations = worker.invocations.read().await;
        assert!(
            !invocations.contains(&invocation_id),
            "invocation should be removed from worker"
        );
    }

    #[tokio::test]
    async fn test_router_msg_defer_invocation() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        // Register a function via the worker so it becomes a deferred handler
        let register_msg = Message::RegisterFunction {
            publication_id: None,
            id: "deferred_func".to_string(),
            description: Some("Deferred function".to_string()),
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };
        engine
            .router_msg(&worker, &register_msg)
            .await
            .expect("register function should succeed");

        let invocation_id = uuid::Uuid::new_v4();

        // Send InvokeFunction which will go through the deferred path
        // (Worker-based handlers return FunctionResult::Deferred)
        let invoke_msg = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: Some(invocation_id),
            function_id: "deferred_func".to_string(),
            data: serde_json::json!({"input": "test"}),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        };

        engine
            .router_msg(&worker, &invoke_msg)
            .await
            .expect("invoke function should succeed");

        // Give the spawned task a chance to run
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // The worker channel should have received an InvokeFunction message
        // (the worker handler forwards the invocation to the worker via its channel)
        let mut found_invoke = false;
        while let Ok(outbound) = rx.try_recv() {
            if let Outbound::Protocol(Message::InvokeFunction { .. }) = outbound {
                found_invoke = true;
                break;
            }
        }
        assert!(
            found_invoke,
            "worker should receive an InvokeFunction message for the deferred invocation"
        );
    }

    #[tokio::test]
    async fn a_null_result_from_the_executor_reaches_the_caller_as_null() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        engine
            .router_msg(
                &worker,
                &Message::RegisterFunction {
                    publication_id: None,
                    id: "kv::get".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: None,
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("register");

        let caller_invocation_id = uuid::Uuid::new_v4();
        engine
            .router_msg_owned(
                &worker,
                Message::InvokeFunction {
                    publication_id: None,
                    fx_context: None,
                    invocation_id: Some(caller_invocation_id),
                    function_id: "kv::get".to_string(),
                    data: json!({ "key": "missing" }),
                    traceparent: None,
                    baggage: None,
                    action: None,
                    metadata: None,
                    namespace: None,
                    caller: None,
                    observe_depth: None,
                    activation: None,
                },
            )
            .await
            .expect("invoke");

        // The executor side of the same worker receives the dispatch.
        let dispatched = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for the dispatch")
            .expect("channel open");
        let executor_invocation_id = match dispatched {
            Outbound::Protocol(Message::InvokeFunction {
                invocation_id: Some(id),
                ..
            }) => id,
            other => panic!("expected InvokeFunction, got {other:?}"),
        };

        // Reply exactly as the wire carries it: the frame says `null`.
        let frame = format!(
            r#"{{"type":"invocationresult","invocation_id":"{executor_invocation_id}","function_id":"kv::get","result":null}}"#
        );
        let reply: Message = serde_json::from_str(&frame).expect("frame parses");
        engine
            .router_msg_owned(&worker, reply)
            .await
            .expect("reply");

        let answered = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for the caller's result")
            .expect("channel open");
        match &answered {
            Outbound::Protocol(Message::InvocationResult {
                invocation_id,
                result,
                error,
                ..
            }) => {
                assert_eq!(*invocation_id, caller_invocation_id);
                assert_eq!(*result, Some(serde_json::Value::Null));
                assert!(error.is_none());
            }
            other => panic!("expected InvocationResult, got {other:?}"),
        }
        let Outbound::Protocol(message) = answered else {
            unreachable!()
        };
        let wire = serde_json::to_string(&message).expect("serializes");
        assert!(
            wire.contains(r#""result":null"#),
            "caller must see null: {wire}"
        );
    }

    #[tokio::test]
    async fn owned_remote_invocation_preserves_namespace_payload_and_metadata() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut caller_rx) = mpsc::channel::<Outbound>(8);
        let caller = WorkerConnection::new(tx);
        let (tx, mut executor_rx) = mpsc::channel::<Outbound>(8);
        let executor = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&executor);
        engine
            .resolve_connection_namespace(&executor, "orders")
            .await;
        engine.cancel_namespace_grace_timer(&executor.id);
        engine
            .router_msg_owned(
                &executor,
                Message::RegisterFunction {
                    publication_id: None,
                    id: "orders::echo".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: None,
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("register remote function");

        let invocation_id = uuid::Uuid::new_v4();
        let payload = json!({"items": [1, null, {"name": "example"}]});
        let metadata = json!({"routing": {"team": "fulfillment"}});
        engine
            .router_msg_owned(
                &caller,
                Message::InvokeFunction {
                    publication_id: None,
                    fx_context: None,
                    invocation_id: Some(invocation_id),
                    function_id: "orders::echo".to_string(),
                    data: payload.clone(),
                    traceparent: None,
                    baggage: None,
                    action: None,
                    metadata: Some(Arc::new(metadata.clone())),
                    namespace: Some("orders".to_string()),
                    caller: None,
                    observe_depth: None,
                    activation: None,
                },
            )
            .await
            .expect("invoke remote function in its namespace");

        let dispatched = tokio::time::timeout(Duration::from_secs(1), executor_rx.recv())
            .await
            .expect("remote dispatch should complete")
            .expect("executor channel is open");
        let Outbound::Protocol(Message::InvokeFunction {
            invocation_id: Some(executor_invocation_id),
            function_id,
            mut data,
            metadata: received_metadata,
            ..
        }) = dispatched
        else {
            panic!("expected remote invocation, got {dispatched:?}");
        };
        assert_eq!(function_id, "orders::echo");
        assert_eq!(received_metadata.as_deref(), Some(&metadata));
        assert_eq!(
            data.as_object_mut().unwrap().remove("_caller_worker_id"),
            Some(json!(caller.id.to_string()))
        );
        assert_eq!(data, payload);

        engine
            .router_msg_owned(
                &executor,
                Message::InvocationResult {
                    invocation_id: executor_invocation_id,
                    function_id,
                    result: Some(data),
                    error: None,
                    traceparent: None,
                    baggage: None,
                    matched: None,
                    delivered: false,
                },
            )
            .await
            .expect("deliver remote response");
        let response = tokio::time::timeout(Duration::from_secs(1), caller_rx.recv())
            .await
            .expect("caller should receive a response")
            .expect("caller channel is open");
        let Outbound::Protocol(Message::InvocationResult {
            invocation_id: response_id,
            result,
            error,
            ..
        }) = response
        else {
            panic!("expected invocation result, got {response:?}");
        };
        assert_eq!(response_id, invocation_id);
        assert_eq!(result, Some(payload));
        assert!(error.is_none());
        assert_eq!(caller.invocation_count().await, 0);
        assert_eq!(executor.invocation_count().await, 0);
    }

    #[tokio::test]
    async fn owned_void_invocation_executes_without_replying_to_supplied_id() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let caller = WorkerConnection::new(tx);
        let (executed_tx, mut executed_rx) = mpsc::channel(1);
        engine.register_function_handler(
            make_request("orders::notify"),
            super::Handler::new(move |input| {
                let executed_tx = executed_tx.clone();
                async move {
                    executed_tx.send(input).await.expect("record execution");
                    FunctionResult::Success(Some(json!({"sent": true})))
                }
            }),
        );
        engine
            .router_msg_owned(
                &caller,
                Message::InvokeFunction {
                    publication_id: None,
                    fx_context: None,
                    invocation_id: Some(uuid::Uuid::new_v4()),
                    function_id: "orders::notify".to_string(),
                    data: json!(["first", "second"]),
                    traceparent: None,
                    baggage: None,
                    action: Some(crate::protocol::CallAction::Void),
                    metadata: None,
                    namespace: None,
                    caller: None,
                    observe_depth: None,
                    activation: None,
                },
            )
            .await
            .expect("dispatch void call");

        let executed = tokio::time::timeout(Duration::from_secs(1), executed_rx.recv())
            .await
            .expect("handler should execute");
        assert_eq!(executed, Some(json!(["first", "second"])));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), rx.recv())
                .await
                .is_err(),
            "a void call must not produce an invocation result"
        );
        assert_eq!(caller.invocation_count().await, 0);
    }

    #[tokio::test]
    async fn test_router_msg_invoke_function_success_sends_invocation_result() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        engine.register_function_handler(
            make_request("engine::success"),
            super::Handler::new(|input| async move {
                FunctionResult::Success(Some(json!({ "echo": input })))
            }),
        );

        let invocation_id = uuid::Uuid::new_v4();
        let invoke_msg = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: Some(invocation_id),
            function_id: "engine::success".to_string(),
            data: json!({ "value": 1 }),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        };

        engine
            .router_msg(&worker, &invoke_msg)
            .await
            .expect("invoke should succeed");

        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for invocation result")
            .expect("channel should produce invocation result");

        match outbound {
            Outbound::Protocol(Message::InvocationResult {
                invocation_id: got_invocation_id,
                function_id,
                result,
                error,
                ..
            }) => {
                assert_eq!(got_invocation_id, invocation_id);
                assert_eq!(function_id, "engine::success");
                assert_eq!(
                    result,
                    Some(json!({
                        "echo": {
                            "_caller_worker_id": worker.id.to_string(),
                            "value": 1
                        }
                    }))
                );
                assert!(error.is_none());
            }
            other => panic!("expected InvocationResult, got {other:?}"),
        }

        assert_eq!(worker.invocation_count().await, 0);
    }

    mod publication_delivery {
        use super::*;
        use crate::{
            engine::fx_graph::RouteInput,
            fx::context::FxPath,
            invocation::encoded::EncodedJson,
            protocol::{
                FEATURE_FX_CONTEXT_V1, FEATURE_FX_FUNCTION_POLICY_V1, FEATURE_FX_PUBLICATION_V1,
            },
        };
        use serde_json::Value;
        use uuid::Uuid;

        async fn peer(
            engine: &Engine,
            ns: &str,
            prefix: Option<&str>,
        ) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
            let (tx, rx) = mpsc::channel(16);
            let mut worker = match prefix {
                Some(prefix) => WorkerConnection::with_session(tx, session_with_prefix(prefix)),
                None => WorkerConnection::new(tx),
            };
            worker.namespace = Some(ns.into());
            engine.worker_registry.register_worker(worker.clone());
            engine.begin_namespace_resolution(&worker);
            assert!(engine.resolve_connection_namespace(&worker, ns).await);
            (worker, rx)
        }

        async fn send(engine: &Engine, worker: &WorkerConnection, frame: Value) {
            engine
                .router_msg(worker, &serde_json::from_value(frame).unwrap())
                .await
                .unwrap();
        }

        async fn publish(
            engine: &Engine,
            host: &WorkerConnection,
            rx: &mut mpsc::Receiver<Outbound>,
            mut registration: Value,
        ) -> Uuid {
            host.features.set(&[
                FEATURE_FX_CONTEXT_V1.into(),
                FEATURE_FX_PUBLICATION_V1.into(),
                FEATURE_FX_FUNCTION_POLICY_V1.into(),
                "observe.v1".into(),
            ]);
            let id = Uuid::new_v4();
            registration["type"] = json!("registerfunction");
            registration["publication_id"] = json!(id);
            registration["effects"] = json!({"grade":"confirmed","earned_by":{"tool":"test","method":"compiled","gaps":[]},"list":[]});
            send(engine, host, registration).await;
            assert!(matches!(next_protocol_frame(rx).await,
                Message::FunctionRegistered { publication_id: Some(accepted), .. } if accepted == id));
            id
        }

        async fn answer(engine: &Engine, worker: &WorkerConnection, id: Uuid, name: &str) {
            send(engine, worker, json!({"type":"invocationresult", "invocation_id":id, "function_id":name, "result":true})).await;
        }

        #[tokio::test]
        async fn delayed_value_and_encoded_handlers_retain_their_checked_publication() {
            ensure_default_meter();
            let engine = Engine::new();
            let ns = "selectors";
            let effective = "tenant::select";
            let (host, mut rx) = peer(&engine, ns, Some("tenant")).await;
            let (caller, mut results) = peer(&engine, "clients", None).await;
            let marked = json!({"id":"select", "request_format":{"type":"object", "properties":{
                "cb":{"type":"string", "x-iii-function-ref":true}
            }}});
            let a = publish(&engine, &host, &mut rx, marked.clone()).await;
            let first = engine.functions.get_handlers(ns, effective).unwrap();
            assert!(
                engine
                    .fx_graphs
                    .check_route(
                        ns,
                        effective,
                        &first.0,
                        None,
                        RouteInput::Payload(&json!({}))
                    )
                    .unwrap()
                    .is_none()
            );
            // Pause after selection. The identical name and socket now publish B.
            let b = publish(&engine, &host, &mut rx, marked).await;
            let second = engine.functions.get_handlers(ns, effective).unwrap();
            assert!(!Arc::ptr_eq(&first.0, &second.0));
            for ((value, encoded), expected) in [(first, a), (second, b)] {
                use crate::invocation::{Dispatch, ObserverDelivery};
                use crate::observer::InvocationCtx;
                use crate::protocol::{Activation, Caller};
                // Both forms go through the activation runner using the captured pair.
                for dispatch in [
                    Dispatch::Value {
                        handler: value.clone(),
                        body: json!({}),
                    },
                    Dispatch::Encoded {
                        handler: encoded.unwrap(),
                        registration: value,
                        body: EncodedJson::shared("{}".into()),
                    },
                ] {
                    let id = Uuid::new_v4();
                    let activation = Activation {
                        observer_id: "listener".into(),
                        activation_id: Some(id.to_string()),
                    };
                    let ctx = InvocationCtx::activation(Caller::default(), 1, activation);
                    let mut delivery = ObserverDelivery::default();
                    let run = engine.invocations.handle_activation(
                        id,
                        effective.into(),
                        ns,
                        dispatch,
                        None,
                        None,
                        None,
                        None,
                        ctx,
                        &mut delivery,
                        None,
                    );
                    let mut run = Box::pin(run);
                    assert!(futures::poll!(&mut run).is_pending());
                    let frame = match rx.try_recv().expect("queued activation") {
                        Outbound::Protocol(msg) => msg,
                        Outbound::Invoke { frame, .. } => {
                            serde_json::from_str(&frame.into_text()).unwrap()
                        }
                        other => panic!("unexpected activation: {other:?}"),
                    };
                    assert!(matches!(frame, Message::InvokeFunction {
                        publication_id: Some(stamp), function_id, fx_context: None, data,
                        activation: Some(activation), observe_depth: Some(1), ..
                    } if stamp == expected && function_id == effective && data == json!({})
                        && activation.observer_id == "listener"));
                    answer(&engine, &host, id, effective).await;
                    assert_eq!(run.await.unwrap().unwrap(), Some(json!(true)));
                }
            }
            let request = Uuid::new_v4();
            let mut invoke = json!({"type":"invokefunction", "function_id":effective, "namespace":ns,
                "invocation_id":request, "publication_id":a, "data":{}});
            // Even a caller that knows the actual old token cannot select A or stamp B.
            for void in [false, true] {
                if void {
                    invoke["action"] = json!({"type":"void"});
                }
                send(&engine, &caller, invoke.clone()).await;
                let Message::InvokeFunction {
                    function_id,
                    publication_id,
                    fx_context,
                    invocation_id: Some(id),
                    ..
                } = next_protocol_frame(&mut rx).await
                else {
                    panic!("expected B")
                };
                assert_eq!(function_id, effective);
                assert_eq!(publication_id, Some(b));
                assert!(fx_context.is_none());
                answer(&engine, &host, id, effective).await;
                if !void {
                    assert!(
                        matches!(next_protocol_frame(&mut results).await, Message::InvocationResult { invocation_id, error: None, .. } if invocation_id == request)
                    );
                }
            }
            assert!(results.try_recv().is_err());
            invoke.as_object_mut().unwrap().remove("action");
            invoke["data"] = json!({"cb":"no::such-function"});
            send(&engine, &caller, invoke.clone()).await;
            assert!(
                matches!(next_protocol_frame(&mut results).await, Message::InvocationResult { error: Some(error), .. } if error.code == "FX_DENIED")
            );
            assert!(rx.try_recv().is_err());

            // The now ordinary replacement is reachable by its legacy local id;
            // the caller-supplied token still has no effect on its wire frame.
            publish(&engine, &host, &mut rx, json!({"id":"select"})).await;
            send(&engine, &caller, invoke).await;
            assert!(
                matches!(next_protocol_frame(&mut rx).await, Message::InvokeFunction { function_id, publication_id: None, fx_context: None, .. } if function_id == "select")
            );
        }

        #[tokio::test]
        async fn forwarding_keeps_the_path_but_dequeue_checks_a_fresh_publication_and_tree() {
            use crate::engine::{ENQUEUE_PROVIDER_FUNCTION_ID, Handler};
            ensure_default_meter();
            let engine = Engine::new();
            let (caller, mut results) = peer(&engine, "clients", None).await;
            let (host, mut rx) = peer(&engine, "jobs", None).await;
            let (queue, mut queued) = peer(&engine, "jobs", None).await;
            let target = "jobs::run";
            let a = publish(&engine, &host, &mut rx, json!({"id":target})).await;
            let provider = json!({"id":ENQUEUE_PROVIDER_FUNCTION_ID});
            let provider = publish(&engine, &queue, &mut queued, provider).await;
            let downstream = engine.clone();
            engine.register_function_handler_ns(
                "clients",
                make_request("client::forward"),
                Handler::new(move |body| {
                    let downstream = downstream.clone();
                    async move {
                        match downstream
                            .call_value_with_metadata_ns(
                                crate::engine::Cause::unknown(),
                                "jobs",
                                target,
                                body,
                                None,
                            )
                            .await
                        {
                            Ok(value) => FunctionResult::Success(value),
                            Err(error) => FunctionResult::Failure(error),
                        }
                    }
                }),
            );
            let scope = serde_json::from_value(json!({"origin":{"worker":"client"},"allowed_effects":[{
                "name":"reader", "grade":"declared", "effects":{"read":"all","connects":"all"}, "unknown":"all"
            }]})).unwrap();
            let parent = FxPath::try_from(vec![scope]).unwrap();
            let lease = caller.fx_bindings.issue("clients", parent.clone()).unwrap();
            let invoke = json!({"type":"invokefunction", "invocation_id":Uuid::new_v4(), "namespace":"clients",
                "function_id":"client::forward", "fx_context":lease.reference(), "data":{}});
            // A real reference and a known publication are not transferable to another socket.
            let mut foreign = invoke.clone();
            foreign["publication_id"] = json!(a);
            send(&engine, &queue, foreign).await;
            assert!(
                matches!(next_protocol_frame(&mut queued).await, Message::InvocationResult { error: Some(error), .. } if error.code == "FX_DENIED")
            );
            send(&engine, &caller, invoke).await;
            let Message::InvokeFunction {
                invocation_id: Some(id),
                publication_id: Some(stamp),
                fx_context: Some(reference),
                ..
            } = next_protocol_frame(&mut rx).await
            else {
                panic!("expected forwarded delivery")
            };
            assert_eq!(stamp, a);
            assert_eq!(
                host.fx_bindings.resolve(Some(reference), "jobs").unwrap(),
                Some(
                    parent
                        .entered("client::forward", false)
                        .entered(target, true)
                )
            );
            assert!(
                host.fx_bindings
                    .resolve(Some(reference), "clients")
                    .is_err()
            );
            answer(&engine, &host, id, target).await;
            assert!(matches!(
                next_protocol_frame(&mut results).await,
                Message::InvocationResult { error: None, .. }
            ));

            send(&engine, &caller, json!({"type":"invokefunction", "invocation_id":Uuid::new_v4(), "namespace":"jobs",
                "function_id":target, "action":{"type":"enqueue","queue":"pending"}, "publication_id":a,
                "fx_context":lease.reference(), "data":{"job":7}})).await;
            let Message::InvokeFunction {
                invocation_id: Some(id),
                function_id,
                publication_id: Some(stamp),
                fx_context: None,
                data,
                ..
            } = next_protocol_frame(&mut queued).await
            else {
                panic!("expected a queue provider call with no path")
            };
            assert_eq!(function_id, ENQUEUE_PROVIDER_FUNCTION_ID);
            assert_eq!(stamp, provider);
            assert_eq!(data["data"], json!({"job":7}));
            assert!(data.get("publication_id").is_none() && data.get("fx_context").is_none());
            assert!(rx.try_recv().is_err());
            answer(&engine, &queue, id, &function_id).await;
            assert!(matches!(
                next_protocol_frame(&mut results).await,
                Message::InvocationResult { error: None, .. }
            ));
            drop(lease);

            // Deliver the stored target and input as the consumer does, after A is gone.
            let b = publish(&engine, &host, &mut rx, json!({"id":target})).await;
            assert_ne!(a, b);
            send(&engine, &queue, json!({"type":"invokefunction", "invocation_id":Uuid::new_v4(),
                "namespace":data["namespace"], "function_id":data["function_id"], "data":data["data"]})).await;
            let Message::InvokeFunction {
                invocation_id: Some(id),
                fx_context: None,
                ..
            } = next_protocol_frame(&mut rx).await
            else {
                panic!("expected a new delivery with no path")
            };
            answer(&engine, &host, id, target).await;
            assert!(matches!(
                next_protocol_frame(&mut queued).await,
                Message::InvocationResult { error: None, .. }
            ));
        }
    }

    #[tokio::test]
    async fn enqueue_action_routes_through_registered_queue_provider() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        let captured = Arc::new(Mutex::new(None));
        let captured_for_handler = captured.clone();

        engine.register_function_handler(
            make_request(super::ENQUEUE_PROVIDER_FUNCTION_ID),
            super::Handler::new(move |input| {
                let captured = captured_for_handler.clone();
                async move {
                    *captured.lock().unwrap() = Some(input);
                    FunctionResult::Success(Some(json!({
                        "messageReceiptId": "provider-must-not-own-the-receipt"
                    })))
                }
            }),
        );

        let invocation_id = uuid::Uuid::new_v4();
        engine
            .router_msg(
                &worker,
                &Message::InvokeFunction {
                    publication_id: None,
                    fx_context: None,
                    invocation_id: Some(invocation_id),
                    function_id: "harness::turn".to_string(),
                    data: json!({"session_id": "s1"}),
                    traceparent: Some(
                        "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01".to_string(),
                    ),
                    baggage: Some("iii.session.id=s1,iii.function.id=harness::send".to_string()),
                    action: Some(crate::protocol::CallAction::Enqueue {
                        queue: "harness-turn".to_string(),
                    }),
                    metadata: None,
                    namespace: None,
                    caller: None,
                    observe_depth: None,
                    activation: None,
                },
            )
            .await
            .unwrap();

        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for enqueue acknowledgement")
            .expect("channel should produce an invocation result");
        let result = match outbound {
            Outbound::Protocol(Message::InvocationResult {
                invocation_id: got_id,
                result,
                error,
                ..
            }) => {
                assert_eq!(got_id, invocation_id);
                assert!(error.is_none());
                result.unwrap()
            }
            other => panic!("expected InvocationResult, got {other:?}"),
        };
        let receipt = result["messageReceiptId"]
            .as_str()
            .expect("engine should return a receipt");
        assert_ne!(receipt, "provider-must-not-own-the-receipt");

        let input = captured.lock().unwrap().clone().unwrap();
        assert_eq!(input["queue"], "harness-turn");
        assert_eq!(input["function_id"], "harness::turn");
        assert_eq!(input["data"], json!({"session_id": "s1"}));
        assert!(
            input.get("namespace").is_none(),
            "default namespace must be omitted for legacy queue providers: {input}"
        );
        assert_eq!(input["messageReceiptId"], receipt);
        assert_eq!(
            input["traceparent"],
            "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01"
        );
        let queued_baggage = input["baggage"].as_str().unwrap();
        assert!(queued_baggage.contains("iii.session.id=s1"));
        assert!(queued_baggage.contains("iii.function.id=harness::turn"));
        assert!(!queued_baggage.contains("harness::send"));
    }

    #[tokio::test]
    async fn enqueue_action_prefers_provider_in_target_namespace() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        let captured = Arc::new(Mutex::new(None));
        let captured_for_handler = captured.clone();
        let legacy_calls = Arc::new(AtomicUsize::new(0));
        let legacy_calls_for_handler = legacy_calls.clone();

        engine.register_function_handler(
            make_request(super::ENQUEUE_PROVIDER_FUNCTION_ID),
            super::Handler::new(move |_input| {
                legacy_calls_for_handler.fetch_add(1, Ordering::SeqCst);
                async move { FunctionResult::Success(None) }
            }),
        );
        engine.register_function_handler_ns(
            "project-a",
            make_request(super::ENQUEUE_PROVIDER_FUNCTION_ID),
            super::Handler::new(move |input| {
                let captured = captured_for_handler.clone();
                async move {
                    *captured.lock().unwrap() = Some(input);
                    FunctionResult::Success(None)
                }
            }),
        );

        let invocation_id = uuid::Uuid::new_v4();
        engine
            .router_msg(
                &worker,
                &Message::InvokeFunction {
                    publication_id: None,
                    fx_context: None,
                    invocation_id: Some(invocation_id),
                    function_id: "harness::turn".to_string(),
                    data: json!({"session_id": "s1"}),
                    traceparent: None,
                    baggage: None,
                    action: Some(crate::protocol::CallAction::Enqueue {
                        queue: "harness-turn".to_string(),
                    }),
                    metadata: None,
                    namespace: Some("project-a".to_string()),
                    caller: None,
                    observe_depth: None,
                    activation: None,
                },
            )
            .await
            .unwrap();

        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for enqueue acknowledgement")
            .expect("channel should produce an invocation result");
        match outbound {
            Outbound::Protocol(Message::InvocationResult { error, .. }) => {
                assert!(error.is_none());
            }
            other => panic!("expected InvocationResult, got {other:?}"),
        }

        let input = captured.lock().unwrap().clone().unwrap();
        assert_eq!(input["namespace"], "project-a");
        assert_eq!(legacy_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn enqueue_action_rejects_legacy_provider_for_namespaced_target() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        let legacy_calls = Arc::new(AtomicUsize::new(0));
        let legacy_calls_for_handler = legacy_calls.clone();

        engine.register_function_handler(
            make_request(super::ENQUEUE_PROVIDER_FUNCTION_ID),
            super::Handler::new(move |input| {
                legacy_calls_for_handler.fetch_add(1, Ordering::SeqCst);
                async move {
                    if input.get("namespace").is_some() {
                        FunctionResult::Failure(crate::protocol::ErrorBody::new(
                            "unknown_field",
                            "legacy provider rejects the namespace field",
                        ))
                    } else {
                        FunctionResult::Success(None)
                    }
                }
            }),
        );

        engine
            .router_msg(
                &worker,
                &Message::InvokeFunction {
                    publication_id: None,
                    fx_context: None,
                    invocation_id: Some(uuid::Uuid::new_v4()),
                    function_id: "harness::turn".to_string(),
                    data: json!({"session_id": "s1"}),
                    traceparent: None,
                    baggage: None,
                    action: Some(crate::protocol::CallAction::Enqueue {
                        queue: "harness-turn".to_string(),
                    }),
                    metadata: None,
                    namespace: Some("project-a".to_string()),
                    caller: None,
                    observe_depth: None,
                    activation: None,
                },
            )
            .await
            .unwrap();

        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for enqueue acknowledgement")
            .expect("channel should produce an invocation result");
        match outbound {
            Outbound::Protocol(Message::InvocationResult { error, .. }) => {
                let error = error.expect("namespaced enqueue must reject a legacy provider");
                assert_eq!(error.code, "enqueue_error");
                assert!(error.message.contains("namespace-aware release"));
                assert!(error.message.contains("project-a"));
            }
            other => panic!("expected InvocationResult, got {other:?}"),
        }

        assert_eq!(
            legacy_calls.load(Ordering::SeqCst),
            0,
            "legacy provider must not receive a namespaced enqueue"
        );
    }

    #[tokio::test]
    async fn enqueue_action_preserves_provider_error_details() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.register_function_handler(
            make_request(super::ENQUEUE_PROVIDER_FUNCTION_ID),
            super::Handler::new(|input| async move {
                FunctionResult::Failure(crate::protocol::ErrorBody {
                    details: input["data"]["details"].as_object().cloned().map(Box::new),
                    ..crate::protocol::ErrorBody::new("provider_error", "test provider declined")
                })
            }),
        );
        for details in [json!(null), json!({}), json!({"nested": {"items": [1, 2]}})] {
            let id = uuid::Uuid::new_v4();
            engine
                .router_msg(
                    &worker,
                    &Message::InvokeFunction {
                        publication_id: None,
                        fx_context: None,
                        invocation_id: Some(id),
                        function_id: "test::read".into(),
                        data: json!({"details": details}),
                        traceparent: None,
                        baggage: None,
                        action: Some(crate::protocol::CallAction::Enqueue {
                            queue: "test".into(),
                        }),
                        metadata: None,
                        namespace: None,
                        caller: None,
                        observe_depth: None,
                        activation: None,
                    },
                )
                .await
                .unwrap();
            let Some(Outbound::Protocol(Message::InvocationResult {
                invocation_id,
                error: Some(error),
                ..
            })) = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
            else {
                panic!("expected a provider error");
            };
            assert_eq!(invocation_id, id);
            assert_eq!(error.code, "enqueue_error");
            assert_eq!(
                error.message,
                crate::protocol::ErrorBody::new("provider_error", "test provider declined")
                    .to_string()
            );
            assert_eq!(error.details.as_deref(), details.as_object());
        }
    }

    #[tokio::test]
    async fn enqueue_action_fails_closed_without_queue_provider() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        engine
            .router_msg(
                &worker,
                &Message::InvokeFunction {
                    publication_id: None,
                    fx_context: None,
                    invocation_id: Some(uuid::Uuid::new_v4()),
                    function_id: "harness::turn".to_string(),
                    data: json!({"session_id": "s1"}),
                    traceparent: None,
                    baggage: None,
                    action: Some(crate::protocol::CallAction::Enqueue {
                        queue: "harness-turn".to_string(),
                    }),
                    metadata: None,
                    namespace: None,
                    caller: None,
                    observe_depth: None,
                    activation: None,
                },
            )
            .await
            .unwrap();

        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for enqueue failure")
            .expect("channel should produce an invocation result");
        match outbound {
            Outbound::Protocol(Message::InvocationResult { error, .. }) => {
                let error = error.expect("enqueue should fail without a provider");
                assert_eq!(error.code, "enqueue_error");
                assert!(error.message.contains("engine::queue::enqueue"));
                // DX: the fail-closed error must tell the user how to fix it.
                assert!(
                    error.message.contains(
                        "iii call -n <compose-daemon-namespace> compose::add worker=queue"
                    ),
                    "expected install guidance, got: {}",
                    error.message
                );
                assert!(
                    !error.message.contains("iii call -n default"),
                    "target function namespace must not be presented as the Compose daemon namespace: {}",
                    error.message
                );
            }
            other => panic!("expected InvocationResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_router_msg_invoke_function_failure_sends_invocation_error() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        engine.register_function_handler(
            make_request("engine::failure"),
            super::Handler::new(|_input| async move {
                FunctionResult::Failure(crate::protocol::ErrorBody {
                    code: "boom".to_string(),
                    message: "handler failed".to_string(),
                    stacktrace: None,
                    details: None,
                })
            }),
        );

        let invocation_id = uuid::Uuid::new_v4();
        let invoke_msg = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: Some(invocation_id),
            function_id: "engine::failure".to_string(),
            data: json!({ "value": 2 }),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        };

        engine
            .router_msg(&worker, &invoke_msg)
            .await
            .expect("invoke should succeed");

        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for invocation result")
            .expect("channel should produce invocation result");

        match outbound {
            Outbound::Protocol(Message::InvocationResult {
                invocation_id: got_invocation_id,
                function_id,
                result,
                error,
                ..
            }) => {
                assert_eq!(got_invocation_id, invocation_id);
                assert_eq!(function_id, "engine::failure");
                assert!(result.is_none());
                let error = error.expect("error should be present");
                assert_eq!(error.code, "boom");
                assert_eq!(error.message, "handler failed");
            }
            other => panic!("expected InvocationResult, got {other:?}"),
        }

        assert_eq!(worker.invocation_count().await, 0);
    }

    #[tokio::test]
    async fn test_router_msg_invoke_function_missing_handler_sends_not_found() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let invocation_id = uuid::Uuid::new_v4();
        let invoke_msg = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: Some(invocation_id),
            function_id: "engine::missing".to_string(),
            data: json!({}),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        };

        engine
            .router_msg(&worker, &invoke_msg)
            .await
            .expect("invoke should succeed");

        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for invocation result")
            .expect("channel should produce invocation result");

        match outbound {
            Outbound::Protocol(Message::InvocationResult {
                invocation_id: got_invocation_id,
                function_id,
                result,
                error,
                ..
            }) => {
                assert_eq!(got_invocation_id, invocation_id);
                assert_eq!(function_id, "engine::missing");
                assert!(result.is_none());
                let error = error.expect("error should be present");
                assert_eq!(error.code, "function_not_found");
            }
            other => panic!("expected InvocationResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn removed_trigger_builtin_over_ws_returns_migration_message() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        engine
            .router_msg(
                &worker,
                &Message::InvokeFunction {
                    publication_id: None,
                    fx_context: None,
                    invocation_id: Some(uuid::Uuid::new_v4()),
                    function_id: "engine::register_trigger".to_string(),
                    data: json!({}),
                    traceparent: None,
                    baggage: None,
                    action: None,
                    metadata: None,
                    namespace: None,
                    caller: None,
                    observe_depth: None,
                    activation: None,
                },
            )
            .await
            .expect("invoke should produce a structured error");

        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timed out waiting for invocation result")
            .expect("channel should produce invocation result");

        let Outbound::Protocol(Message::InvocationResult { error, .. }) = outbound else {
            panic!("expected InvocationResult");
        };
        let error = error.expect("removed function should return an error");
        assert_eq!(error.code, "function_not_found");
        assert_eq!(
            error.message,
            "`engine::register_trigger` was removed in iii 0.26: use `observe` / \
             `engine::observers::dispose`; update the worker"
        );
    }

    // ---------------------------------------------------------------
    // 2. Engine state management tests
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn test_engine_new() {
        ensure_default_meter();
        let engine = Engine::new();

        // All registries should be empty
        assert_eq!(
            engine.functions.functions.len(),
            0,
            "functions registry should be empty"
        );
        assert!(engine.observers.observers().is_empty(), "no observers");
        assert_eq!(
            engine.worker_registry.workers.len(),
            0,
            "worker registry should be empty"
        );
    }

    #[tokio::test]
    async fn test_engine_send_msg() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let sent = engine.send_msg(&worker, Message::Ping).await;
        assert!(sent, "send_msg should return true on success");

        let received = rx.recv().await.expect("should receive a message");
        match received {
            Outbound::Protocol(Message::Ping) => {} // expected
            other => panic!("expected Ping, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_engine_send_msg_returns_false_when_channel_closed() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, rx) = mpsc::channel::<Outbound>(1);
        drop(rx);
        let worker = WorkerConnection::new(tx);

        let sent = engine.send_msg(&worker, Message::Ping).await;
        assert!(!sent, "send_msg should return false on closed channels");
    }

    #[tokio::test]
    async fn test_engine_call_success_failure_missing_and_serialization_error() {
        ensure_default_meter();
        let engine = Engine::new();

        engine.register_function_handler(
            make_request("engine::call_ok"),
            super::Handler::new(|input| async move {
                FunctionResult::Success(Some(json!({ "payload": input })))
            }),
        );
        engine.register_function_handler(
            make_request("engine::call_fail"),
            super::Handler::new(|_input| async move {
                FunctionResult::Failure(crate::protocol::ErrorBody {
                    code: "call_failed".to_string(),
                    message: "call handler failed".to_string(),
                    stacktrace: None,
                    details: None,
                })
            }),
        );

        let ok = engine
            .call(
                crate::engine::Cause::unknown(),
                "engine::call_ok",
                json!({ "hello": "world" }),
            )
            .await
            .expect("success call should succeed");
        assert_eq!(ok, Some(json!({ "payload": { "hello": "world" } })));

        let err = engine
            .call(
                crate::engine::Cause::unknown(),
                "engine::call_fail",
                json!({ "hello": "world" }),
            )
            .await
            .expect_err("failure call should return ErrorBody");
        assert_eq!(err.code, "call_failed");

        let missing = engine
            .call(
                crate::engine::Cause::unknown(),
                "engine::does_not_exist",
                json!({}),
            )
            .await
            .expect_err("missing function should return ErrorBody");
        assert_eq!(missing.code, "function_not_found");

        let serialization = engine
            .call(
                crate::engine::Cause::unknown(),
                "engine::call_ok",
                FailingSerialize,
            )
            .await
            .expect_err("serialize failure should return ErrorBody");
        assert_eq!(serialization.code, "serialization_error");
    }

    #[tokio::test]
    async fn test_router_msg_register_http_invocation_without_http_module_is_ignored() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let register_message = Message::RegisterFunction {
            publication_id: None,
            id: "external.without_module".to_string(),
            description: Some("external function".to_string()),
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: Some(HttpInvocationRef {
                url: "http://example.com/lambda".to_string(),
                method: crate::invocation::method::HttpMethod::Post,
                timeout_ms: Some(30000),
                headers: HashMap::new(),
                auth: None,
            }),
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };

        engine
            .router_msg(&worker, &register_message)
            .await
            .expect("register message should not fail");

        assert!(
            engine
                .functions
                .get(
                    crate::protocol::DEFAULT_NAMESPACE,
                    "external.without_module"
                )
                .is_none()
        );
        assert!(
            !worker
                .has_external_function_id("external.without_module")
                .await
        );
    }

    #[tokio::test]
    async fn test_router_msg_unregister_external_without_http_module_removes_function() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        // Ownership gate on UnregisterFunction requires the worker to be the
        // recorded owner. This test sidesteps `router_msg` to seed state, so
        // it claims the id before registering it, as the registration does.
        engine
            .claim_external_function(
                crate::protocol::DEFAULT_NAMESPACE,
                worker.id,
                "external.cleanup",
            )
            .expect("uncontested claim");
        engine.register_function_handler(
            make_request("external.cleanup"),
            super::Handler::new(|_input| async move { FunctionResult::Success(None) }),
        );
        engine.service_registry.register_service_from_function_id(
            crate::protocol::DEFAULT_NAMESPACE,
            "external.cleanup",
        );
        worker
            .include_external_function_id("external.cleanup")
            .await;

        engine
            .router_msg(
                &worker,
                &Message::UnregisterFunction {
                    id: "external.cleanup".to_string(),
                },
            )
            .await
            .expect("unregister should succeed");

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "external.cleanup")
                .is_none()
        );
        assert!(!worker.has_external_function_id("external.cleanup").await);
        assert!(!engine.service_registry.services.contains_key(&(
            crate::protocol::DEFAULT_NAMESPACE.to_string(),
            "external".to_string()
        )));
    }

    #[tokio::test]
    async fn test_engine_remember_invocation() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        // Attempting to remember an invocation for a non-existent function
        // should return a function_not_found error
        let result = engine
            .remember_invocation(
                &worker,
                Some(uuid::Uuid::new_v4()),
                "nonexistent_func",
                None,
                serde_json::json!({}),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await;

        match result {
            Ok(Err(err)) => {
                assert_eq!(err.code, "function_not_found");
            }
            other => panic!(
                "expected Ok(Err(function_not_found)), got {:?}",
                other.map(|r| r.map(|_| "Ok(...)").map_err(|e| e.code))
            ),
        }
    }

    #[tokio::test]
    async fn test_engine_remove_function() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        // Register a function
        let msg = Message::RegisterFunction {
            publication_id: None,
            id: "to_remove".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };
        engine
            .router_msg(&worker, &msg)
            .await
            .expect("register should succeed");

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "to_remove")
                .is_some()
        );

        // Remove it directly
        engine.remove_function(crate::protocol::DEFAULT_NAMESPACE, "to_remove");

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "to_remove")
                .is_none(),
            "function should be removed"
        );
    }

    // ---------------------------------------------------------------
    // 3. Worker cleanup tests
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn test_cleanup_worker_removes_functions() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        // Register the worker in the registry so cleanup can unregister it
        engine.worker_registry.register_worker(worker.clone());

        // Register multiple functions via router_msg
        for name in &["cleanup_func_a", "cleanup_func_b", "cleanup_func_c"] {
            let msg = Message::RegisterFunction {
                publication_id: None,
                id: name.to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
                invocation: None,
                args_format: None,
                private: false,
                observable: true,
                observe: None,
                effects: None,
            };
            engine
                .router_msg(&worker, &msg)
                .await
                .expect("register should succeed");
        }

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "cleanup_func_a")
                .is_some()
        );
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "cleanup_func_b")
                .is_some()
        );
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "cleanup_func_c")
                .is_some()
        );

        // Cleanup the worker
        engine.cleanup_worker(&worker).await;

        // All functions should be removed
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "cleanup_func_a")
                .is_none(),
            "cleanup_func_a should be removed"
        );
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "cleanup_func_b")
                .is_none(),
            "cleanup_func_b should be removed"
        );
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "cleanup_func_c")
                .is_none(),
            "cleanup_func_c should be removed"
        );

        // Worker should be unregistered from worker registry
        assert!(
            engine.worker_registry.get_worker(&worker.id).is_none(),
            "worker should be unregistered"
        );
    }

    // ---------------------------------------------------------------
    // 4. handle_telemetry_frame tests
    // ---------------------------------------------------------------

    #[tokio::test]
    async fn test_handle_telemetry_frame_traces() {
        ensure_default_meter();
        let peer: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();

        // Construct a frame with the OTLP prefix followed by valid (but empty) JSON
        let mut frame = Vec::from(b"OTLP" as &[u8]);
        frame.extend_from_slice(b"{}");

        let handled = super::handle_telemetry_frame(&frame, &peer).await;
        assert!(handled, "OTLP-prefixed frame should be handled");
    }

    #[tokio::test]
    async fn test_handle_telemetry_frame_metrics() {
        ensure_default_meter();
        let peer: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();

        // Construct a frame with the MTRC prefix followed by valid (but empty) JSON
        let mut frame = Vec::from(b"MTRC" as &[u8]);
        frame.extend_from_slice(b"{}");

        let handled = super::handle_telemetry_frame(&frame, &peer).await;
        assert!(handled, "MTRC-prefixed frame should be handled");
    }

    #[tokio::test]
    async fn test_handle_telemetry_frame_logs() {
        ensure_default_meter();
        let peer: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();

        // Construct a frame with the LOGS prefix followed by valid (but empty) JSON
        let mut frame = Vec::from(b"LOGS" as &[u8]);
        frame.extend_from_slice(b"{}");

        let handled = super::handle_telemetry_frame(&frame, &peer).await;
        assert!(handled, "LOGS-prefixed frame should be handled");
    }

    #[tokio::test]
    async fn test_handle_telemetry_frame_unknown_prefix() {
        ensure_default_meter();
        let peer: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();

        // A frame without any known telemetry prefix should not be handled
        let frame = b"UNKNOWN some data here";

        let handled = super::handle_telemetry_frame(frame, &peer).await;
        assert!(!handled, "unknown prefix should not be handled");
    }

    #[tokio::test]
    async fn test_handle_telemetry_frame_invalid_utf8() {
        ensure_default_meter();
        let peer: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();

        // OTLP prefix followed by invalid UTF-8 bytes
        let mut frame = Vec::from(b"OTLP" as &[u8]);
        frame.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x80]);

        let handled = super::handle_telemetry_frame(&frame, &peer).await;
        assert!(
            handled,
            "OTLP frame with invalid UTF-8 should still be handled (returns early with true)"
        );
    }

    // =========================================================================
    // router_msg: Ping / Pong / WorkerRegistered
    // =========================================================================

    #[tokio::test]
    async fn test_router_msg_ping_sends_pong() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        engine
            .router_msg(&worker, &Message::Ping)
            .await
            .expect("Ping should succeed");

        // Engine should send Pong back through the channel
        let outbound = rx.try_recv().expect("should have received a message");
        match outbound {
            Outbound::Protocol(msg) => {
                assert!(
                    matches!(msg, Message::Pong),
                    "Expected Pong message, got {:?}",
                    msg
                );
            }
            other => panic!("Expected Protocol message, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_router_msg_pong_is_noop() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        engine
            .router_msg(&worker, &Message::Pong)
            .await
            .expect("Pong should succeed");

        // No message should be sent back
        assert!(
            rx.try_recv().is_err(),
            "Pong should not produce any outbound message"
        );
    }

    #[tokio::test]
    async fn test_router_msg_worker_registered_is_noop() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let msg = Message::WorkerRegistered {
            worker_id: "some-worker-id".to_string(),
            reattach_token: None,
            features: Vec::new(),
        };

        engine
            .router_msg(&worker, &msg)
            .await
            .expect("WorkerRegistered should succeed (no-op)");

        // Should not produce any response
        assert!(
            rx.try_recv().is_err(),
            "WorkerRegistered should not produce any outbound message"
        );
    }

    // ── A namespace named and left blank ─────────────────────────────────
    //
    // The SDKs each refuse this at construction, in four different ways, and
    // one of them (the browser) did not refuse it at all. The engine is the
    // one party every client goes through, so it refuses too -- and it refuses
    // rather than reading blank as absent, because the two ask for opposite
    // things.

    #[tokio::test]
    async fn a_blank_namespace_on_invoke_is_answered_not_routed() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());

        engine
            .router_msg(
                &worker,
                &Message::InvokeFunction {
                    publication_id: None,
                    fx_context: None,
                    invocation_id: Some(uuid::Uuid::new_v4()),
                    function_id: "svc::run".to_string(),
                    data: serde_json::json!({}),
                    traceparent: None,
                    baggage: None,
                    action: None,
                    metadata: None,
                    namespace: Some(String::new()),
                    caller: None,
                    observe_depth: None,
                    activation: None,
                },
            )
            .await
            .expect("the message is handled, not dropped");

        let out = rx.try_recv().expect("the caller must be answered");
        let Outbound::Protocol(Message::InvocationResult { error, .. }) = out else {
            panic!("expected an InvocationResult, got {out:?}");
        };
        let error = error.expect("a blank namespace is an error, not a miss");
        assert_eq!(error.code, crate::protocol::INVALID_NAMESPACE);
    }

    // =========================================================================
    // router_msg: RegisterService
    // =========================================================================

    #[tokio::test]
    async fn test_router_msg_register_service() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let msg = Message::RegisterService {
            id: "service-1".to_string(),
            name: "my-service".to_string(),
            description: Some("A test service".to_string()),
            parent_service_id: None,
        };

        engine
            .router_msg(&worker, &msg)
            .await
            .expect("RegisterService should succeed");

        // Verify the service was registered
        assert!(
            engine.service_registry.services.contains_key(&(
                crate::protocol::DEFAULT_NAMESPACE.to_string(),
                "my-service".to_string()
            )),
            "Service should be registered in the service registry"
        );
    }

    #[tokio::test]
    async fn test_router_msg_register_service_without_description() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let msg = Message::RegisterService {
            id: "service-2".to_string(),
            name: "minimal-service".to_string(),
            description: None,
            parent_service_id: None,
        };

        engine
            .router_msg(&worker, &msg)
            .await
            .expect("RegisterService without description should succeed");

        assert!(engine.service_registry.services.contains_key(&(
            crate::protocol::DEFAULT_NAMESPACE.to_string(),
            "minimal-service".to_string()
        )));
    }

    // =========================================================================
    // router_msg: InvocationResult with error
    // =========================================================================

    #[tokio::test]
    async fn test_router_msg_invocation_result_with_error() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let invocation_id = uuid::Uuid::new_v4();
        worker.add_invocation(invocation_id).await;

        let msg = Message::InvocationResult {
            invocation_id,
            function_id: "some_func".to_string(),
            result: None,
            error: Some(crate::protocol::ErrorBody {
                code: "timeout".to_string(),
                message: "Function timed out".to_string(),
                stacktrace: None,
                details: None,
            }),
            traceparent: None,
            baggage: None,
            matched: None,
            delivered: false,
        };

        engine
            .router_msg(&worker, &msg)
            .await
            .expect("InvocationResult with error should succeed");

        // Invocation should have been removed from worker
        let invocations = worker.invocations.read().await;
        assert!(!invocations.contains(&invocation_id));
    }

    // =========================================================================
    // cleanup_worker: no functions registered (empty worker)
    // =========================================================================

    #[tokio::test]
    async fn test_cleanup_worker_empty_worker() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        // Register the worker
        engine.worker_registry.register_worker(worker.clone());
        assert!(engine.worker_registry.workers.contains_key(&worker.id));

        // Cleanup an empty worker (no functions, no invocations)
        engine.cleanup_worker(&worker).await;

        // Worker should be unregistered
        assert!(!engine.worker_registry.workers.contains_key(&worker.id));
    }

    #[tokio::test]
    async fn test_cleanup_worker_with_registered_functions() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        // Register the worker
        engine.worker_registry.register_worker(worker.clone());

        // Register a function via the worker
        let msg = Message::RegisterFunction {
            publication_id: None,
            id: "cleanup_func".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };
        engine
            .router_msg(&worker, &msg)
            .await
            .expect("register should succeed");

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "cleanup_func")
                .is_some()
        );

        // Now cleanup
        engine.cleanup_worker(&worker).await;

        // Function should be removed
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "cleanup_func")
                .is_none()
        );
        // Worker should be unregistered
        assert!(!engine.worker_registry.workers.contains_key(&worker.id));
    }

    #[tokio::test]
    async fn test_cleanup_worker_preserves_function_owned_by_another_worker() {
        // Regression guard for the dev-loop reload race: the old worker's
        // disconnect cleanup used to fire after a new worker had already
        // re-registered the same function_id, and cleanup_worker would
        // unconditionally remove the function from the engine's global
        // registry — deleting the new worker's fresh registration. The
        // observable symptom was "change a file and endpoints stop
        // working until the next reload". Post-fix, cleanup_worker walks
        // worker_registry to see if any other live worker still claims
        // the function_id and skips the remove in that case.
        ensure_default_meter();
        let engine = Engine::new();

        // OLD worker — connected first, registers `shared_func`.
        let (tx_old, _rx_old) = mpsc::channel::<Outbound>(8);
        let old_worker = WorkerConnection::new(tx_old);
        engine.worker_registry.register_worker(old_worker.clone());
        let register_msg = Message::RegisterFunction {
            publication_id: None,
            id: "shared_func".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };
        engine
            .router_msg(&old_worker, &register_msg)
            .await
            .expect("old worker register should succeed");
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "shared_func")
                .is_some()
        );

        // The old connection drops out of the registry, but its
        // `cleanup_worker` has not run yet — the fast-restart race, where
        // the host watcher spawns a new VM process that beats the engine's
        // disconnect handling for the old one. Only a departed incumbent's
        // lease is takeable; while it is still registered, the newcomer is a
        // namespace conflict and `claim_function` rejects it.
        engine.worker_registry.unregister_worker(&old_worker.id);

        // NEW worker connects, re-registers the same function_id.
        let (tx_new, _rx_new) = mpsc::channel::<Outbound>(8);
        let new_worker = WorkerConnection::new(tx_new);
        engine.worker_registry.register_worker(new_worker.clone());
        engine
            .router_msg(&new_worker, &register_msg)
            .await
            .expect("new worker register should succeed");
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "shared_func")
                .is_some(),
            "new worker's registration should be in the function_registry"
        );

        // Now the OLD worker's cleanup fires — simulating the late
        // disconnect-detection path. Without the ownership check,
        // this would remove shared_func out from under the new
        // worker.
        engine.cleanup_worker(&old_worker).await;

        // Function must still be registered: the new worker owns it.
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "shared_func")
                .is_some(),
            "cleanup of old worker must not remove a function owned by a live new worker"
        );
        // The old worker itself should be unregistered.
        assert!(!engine.worker_registry.workers.contains_key(&old_worker.id));
        // And the new worker should still be in the registry.
        assert!(
            engine.worker_registry.workers.contains_key(&new_worker.id),
            "new worker should remain registered after old worker cleanup"
        );
    }

    #[tokio::test]
    async fn test_cleanup_worker_preserves_external_function_owned_by_another_worker() {
        // HTTP-invocation variant of the regular-function regression: when an
        // HTTP-invocation function is re-registered by a fresh worker before
        // the old worker's cleanup fires, cleanup_worker must not unregister
        // the function from the http_functions module nor from the engine's
        // global registry. Covers the http_module-present branch of
        // cleanup_worker's external_functions loop.
        ensure_default_meter();
        let engine = Arc::new(Engine::new());

        let http_functions_config = HttpFunctionsConfig {
            security: SecurityConfig {
                require_https: false,
                block_private_ips: false,
                url_allowlist: vec!["*".to_string()],
            },
        };
        let http_functions_module = HttpFunctionsWorker::create(
            engine.clone(),
            Some(serde_json::to_value(&http_functions_config).expect("serialize config")),
        )
        .await
        .expect("create module");
        http_functions_module
            .initialize()
            .await
            .expect("initialize module");

        let make_msg = || Message::RegisterFunction {
            publication_id: None,
            id: "external.shared".to_string(),
            description: Some("shared external".to_string()),
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: Some(HttpInvocationRef {
                url: "http://example.com/shared".to_string(),
                method: crate::invocation::method::HttpMethod::Post,
                timeout_ms: Some(30000),
                headers: HashMap::new(),
                auth: None,
            }),
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };

        let (tx_old, _rx_old) = mpsc::channel::<Outbound>(8);
        let old_worker = WorkerConnection::new(tx_old);
        engine.worker_registry.register_worker(old_worker.clone());
        engine
            .router_msg(&old_worker, &make_msg())
            .await
            .expect("old worker register should succeed");
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "external.shared")
                .is_some()
        );
        let http_module = engine
            .service_registry
            .get_service::<HttpFunctionsWorker>("http_functions")
            .expect("http_functions service registered");
        assert!(
            http_module
                .http_functions()
                .contains_key(&(DEFAULT_NAMESPACE.to_string(), "external.shared".to_string()))
        );

        // As in the regular-function variant: the old connection is gone from
        // the registry but its cleanup has not fired yet, which is what makes
        // the new worker's claim a takeover rather than a conflict.
        engine.worker_registry.unregister_worker(&old_worker.id);

        let (tx_new, _rx_new) = mpsc::channel::<Outbound>(8);
        let new_worker = WorkerConnection::new(tx_new);
        engine.worker_registry.register_worker(new_worker.clone());
        engine
            .router_msg(&new_worker, &make_msg())
            .await
            .expect("new worker register should succeed");

        engine.cleanup_worker(&old_worker).await;

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "external.shared")
                .is_some(),
            "cleanup of old worker must not remove an external function still owned by a live new worker"
        );
        assert!(
            http_module
                .http_functions()
                .contains_key(&(DEFAULT_NAMESPACE.to_string(), "external.shared".to_string())),
            "http_functions module must still have the entry the new worker owns"
        );
        assert!(!engine.worker_registry.workers.contains_key(&old_worker.id));
        assert!(engine.worker_registry.workers.contains_key(&new_worker.id));
    }

    #[tokio::test]
    async fn test_cleanup_worker_preserves_external_function_without_http_module() {
        // Fallback branch of cleanup_worker's external_functions loop: when
        // the http_functions service is not registered, the cleanup falls
        // through to remove_function_from_engine. Verify the ownership
        // check still skips removal in that path.
        ensure_default_meter();
        let engine = Engine::new();

        // Two workers, both manually placed in the registry with an external
        // function id present. We set up state directly because RegisterFunction
        // with `invocation: Some(_)` requires the http_functions service.
        let (tx_old, _rx_old) = mpsc::channel::<Outbound>(8);
        let old_worker = WorkerConnection::new(tx_old);
        old_worker
            .include_external_function_id("external.shared.no_http")
            .await;
        engine.worker_registry.register_worker(old_worker.clone());

        let (tx_new, _rx_new) = mpsc::channel::<Outbound>(8);
        let new_worker = WorkerConnection::new(tx_new);
        new_worker
            .include_external_function_id("external.shared.no_http")
            .await;
        engine.worker_registry.register_worker(new_worker.clone());

        // Seed the global functions registry as if the new worker had
        // registered it (the http_functions branch is what would normally
        // populate this; the fallback path's job is to avoid clobbering it).
        engine.service_registry.register_service_from_function_id(
            crate::protocol::DEFAULT_NAMESPACE,
            "external.shared.no_http",
        );

        engine.cleanup_worker(&old_worker).await;

        // service_registry entries persist across cleanup of old; new owns it.
        // The key assertion: cleanup did NOT call remove_function_from_engine
        // for this id. We can't directly observe the call site, but we can
        // check that cleanup proceeded (old removed) and the new worker's
        // external_function_ids set is intact.
        assert!(!engine.worker_registry.workers.contains_key(&old_worker.id));
        let live_new = engine
            .worker_registry
            .get_worker(&new_worker.id)
            .expect("new worker still registered");
        assert!(
            live_new
                .has_external_function_id("external.shared.no_http")
                .await,
            "new worker's external function id must survive old worker cleanup"
        );
    }

    #[tokio::test]
    async fn test_remove_worker_registrations_skips_ws_owned_ids() {
        // The in-process reload path calls `remove_worker_registrations`
        // with a set of function_ids captured during a scope. If a WS
        // worker is currently the owner of one of those ids (regular or
        // HTTP-invocation — now one `function_owners` map), the removal
        // must be skipped so the live WS registration survives.
        ensure_default_meter();
        let engine = Engine::new();

        // WS worker owns `ws_fn` via the non-invocation path.
        let (tx_ws, _rx_ws) = mpsc::channel::<Outbound>(8);
        let ws_worker = WorkerConnection::new(tx_ws);
        engine.worker_registry.register_worker(ws_worker.clone());
        engine
            .router_msg(
                &ws_worker,
                &Message::RegisterFunction {
                    publication_id: None,
                    id: "ws_fn".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: None,
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("WS worker register should succeed");
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "ws_fn")
                .is_some()
        );
        assert!(engine.function_owners.contains_key(&(
            crate::protocol::DEFAULT_NAMESPACE.to_string(),
            "ws_fn".to_string()
        )));

        // Also seed an External-owned id directly — we don't run the
        // HTTP registration path here (it requires the http_functions
        // service), so we populate `function_owners` with an External
        // entry by hand to exercise the skip branch for that kind.
        engine.function_owners.insert(
            (
                crate::protocol::DEFAULT_NAMESPACE.to_string(),
                "ext_fn".to_string(),
            ),
            (ws_worker.id, super::InvocationKind::External),
        );

        // Simulate an in-process worker teardown whose scope captured
        // both ids. Before the ownership check was added, this loop
        // would unconditionally call `remove_function_from_engine`
        // and wipe the WS worker's live registrations.
        let regs = crate::workers::reload::WorkerRegistrations {
            function_ids: vec!["ws_fn".to_string(), "ext_fn".to_string()],
        };
        engine.remove_worker_registrations(&regs);

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "ws_fn")
                .is_some(),
            "WS-owned non-invocation function must survive in-process teardown"
        );
        assert!(
            engine.function_owners.contains_key(&(
                crate::protocol::DEFAULT_NAMESPACE.to_string(),
                "ws_fn".to_string()
            )),
            "ownership entry for the WS worker must be intact"
        );
        assert!(
            engine.function_owners.contains_key(&(
                crate::protocol::DEFAULT_NAMESPACE.to_string(),
                "ext_fn".to_string()
            )),
            "external ownership entry for the WS worker must be intact"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_concurrent_register_and_cleanup_preserves_function() {
        // Regression guard for the fast-restart race at its actual
        // interleaving. The sequential tests above verify post-conditions
        // but never exercise the TOCTOU window that `DashMap::remove_if`
        // and the claim-before-register ordering were meant to close.
        // This test runs register-on-new-worker concurrently with
        // cleanup-of-old-worker across many iterations on fresh Engines,
        // asserting the new worker's registration survives every time.
        //
        // If someone reverted `remove_if` back to `contains_key`+`remove`,
        // or moved `claim_function` back below `include_function_id.await`,
        // this test would start failing intermittently under load.
        ensure_default_meter();

        for _ in 0..50 {
            let engine = Arc::new(Engine::new());

            let (tx_old, _rx_old) = mpsc::channel::<Outbound>(8);
            let old_worker = WorkerConnection::new(tx_old);
            engine.worker_registry.register_worker(old_worker.clone());
            engine
                .router_msg(
                    &old_worker,
                    &Message::RegisterFunction {
                        publication_id: None,
                        id: "raced_fn".to_string(),
                        description: None,
                        request_format: None,
                        response_format: None,
                        metadata: None,
                        invocation: None,
                        args_format: None,
                        private: false,
                        observable: true,
                        observe: None,
                        effects: None,
                    },
                )
                .await
                .expect("old worker register should succeed");

            // The old connection has dropped out of the registry — that is
            // what makes its lease claimable at all — but its `cleanup_worker`
            // has not run yet. That gap is the TOCTOU window under test.
            engine.worker_registry.unregister_worker(&old_worker.id);

            let (tx_new, _rx_new) = mpsc::channel::<Outbound>(8);
            let new_worker = WorkerConnection::new(tx_new);
            engine.worker_registry.register_worker(new_worker.clone());

            let engine_for_register = engine.clone();
            let new_worker_for_register = new_worker.clone();
            let register_handle = tokio::spawn(async move {
                engine_for_register
                    .router_msg(
                        &new_worker_for_register,
                        &Message::RegisterFunction {
                            publication_id: None,
                            id: "raced_fn".to_string(),
                            description: None,
                            request_format: None,
                            response_format: None,
                            metadata: None,
                            invocation: None,
                            args_format: None,
                            private: false,
                            observable: true,
                            observe: None,
                            effects: None,
                        },
                    )
                    .await
                    .expect("new worker register should succeed");
            });

            let engine_for_cleanup = engine.clone();
            let old_worker_for_cleanup = old_worker.clone();
            let cleanup_handle = tokio::spawn(async move {
                engine_for_cleanup
                    .cleanup_worker(&old_worker_for_cleanup)
                    .await;
            });

            register_handle.await.expect("register task");
            cleanup_handle.await.expect("cleanup task");

            assert!(
                engine
                    .functions
                    .get(crate::protocol::DEFAULT_NAMESPACE, "raced_fn")
                    .is_some(),
                "new worker's registration must survive concurrent cleanup of old worker"
            );
            let owner = engine
                .function_owners
                .get(&(
                    crate::protocol::DEFAULT_NAMESPACE.to_string(),
                    "raced_fn".to_string(),
                ))
                .expect("function_owners must still have raced_fn");
            assert_eq!(
                owner.0, new_worker.id,
                "the new worker should be the recorded owner after the race"
            );
        }
    }

    #[tokio::test]
    async fn test_reattach_evicts_old_worker_and_cleanup_is_idempotent() {
        // Reconnect kill loop fix (iii-hq/iii#1975): a reconnecting worker
        // presents its previous connection's id + reattach token via
        // `Message::Reattach`. With no reader attached, the engine must
        // retire the old connection directly (so the replay lands on a clean
        // slate) and signal eviction; a later exit-path `cleanup_worker`
        // must then be a completed no-op.
        ensure_default_meter();
        let engine = Engine::new();

        // OLD connection registers fn1.
        let (tx_old, _rx_old) = mpsc::channel::<Outbound>(8);
        let old_worker = WorkerConnection::new(tx_old);
        engine.worker_registry.register_worker(old_worker.clone());
        engine
            .router_msg(
                &old_worker,
                &Message::RegisterFunction {
                    publication_id: None,
                    id: "fn1".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: None,
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("old register");
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "fn1")
                .is_some()
        );

        // NEW connection reattaches, presenting the old worker's id + token.
        let (tx_new, _rx_new) = mpsc::channel::<Outbound>(8);
        let new_worker = WorkerConnection::new(tx_new);
        engine.worker_registry.register_worker(new_worker.clone());
        engine
            .router_msg(
                &new_worker,
                &Message::Reattach {
                    previous_worker_id: old_worker.id.to_string(),
                    reattach_token: Some(old_worker.reattach_token.to_string()),
                },
            )
            .await
            .expect("reattach");

        // Old connection retired: gone from the registry, its fn released,
        // and its read loop woken to exit.
        assert!(!engine.worker_registry.workers.contains_key(&old_worker.id));
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "fn1")
                .is_none(),
            "old connection's function released on reattach"
        );
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            old_worker.evict.notified(),
        )
        .await
        .expect("evicted old worker's read loop must be signalled to exit");

        // NEW connection replays fn1 (owned by new now).
        engine
            .router_msg(
                &new_worker,
                &Message::RegisterFunction {
                    publication_id: None,
                    id: "fn1".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: None,
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("new register");
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "fn1")
                .is_some()
        );
        assert_eq!(
            engine
                .function_owners
                .get(&(
                    crate::protocol::DEFAULT_NAMESPACE.to_string(),
                    "fn1".to_string()
                ))
                .unwrap()
                .0,
            new_worker.id
        );

        // The evicted old socket task now runs its own exit-path cleanup. It
        // must NOT tear down fn1 (now owned by the new connection).
        engine.cleanup_worker(&old_worker).await;
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "fn1")
                .is_some(),
            "idempotent cleanup of the evicted old connection must not touch the live function"
        );
        assert_eq!(
            engine
                .function_owners
                .get(&(
                    crate::protocol::DEFAULT_NAMESPACE.to_string(),
                    "fn1".to_string()
                ))
                .unwrap()
                .0,
            new_worker.id
        );
        assert!(engine.worker_registry.workers.contains_key(&new_worker.id));
    }

    #[tokio::test]
    async fn test_reattach_with_reader_awaits_the_readers_own_cleanup() {
        // When the old connection has a live read loop (the production
        // path), Reattach must evict it and WAIT for the reader's own
        // exit-path cleanup to complete before returning — never run
        // teardown concurrently with a still-draining reader.
        ensure_default_meter();
        let engine = Arc::new(Engine::new());

        let (tx_old, _rx_old) = mpsc::channel::<Outbound>(8);
        let old_worker = WorkerConnection::new(tx_old);
        old_worker
            .has_reader
            .store(true, std::sync::atomic::Ordering::SeqCst);
        engine.worker_registry.register_worker(old_worker.clone());
        engine
            .router_msg(
                &old_worker,
                &Message::RegisterFunction {
                    publication_id: None,
                    id: "reader_fn".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: None,
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("old register");

        // Simulated read loop: wait for eviction, then run the exit-path
        // cleanup — exactly what handle_worker does.
        let reader = {
            let engine = engine.clone();
            let old = old_worker.clone();
            tokio::spawn(async move {
                old.evict.notified().await;
                engine.cleanup_worker(&old).await;
            })
        };

        let (tx_new, _rx_new) = mpsc::channel::<Outbound>(8);
        let new_worker = WorkerConnection::new(tx_new);
        engine.worker_registry.register_worker(new_worker.clone());
        engine
            .router_msg(
                &new_worker,
                &Message::Reattach {
                    previous_worker_id: old_worker.id.to_string(),
                    reattach_token: Some(old_worker.reattach_token.to_string()),
                },
            )
            .await
            .expect("reattach");

        // Reattach returned => the reader-driven cleanup COMPLETED: old
        // connection gone, its registration released.
        assert!(!engine.worker_registry.workers.contains_key(&old_worker.id));
        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "reader_fn")
                .is_none()
        );
        assert!(*old_worker.cleanup_done.borrow());
        tokio::time::timeout(std::time::Duration::from_secs(1), reader)
            .await
            .expect("reader task must have exited")
            .expect("reader task must not panic");
    }

    #[tokio::test]
    async fn test_reattach_requires_matching_token() {
        // Worker ids are publicly discoverable (engine::workers::list,
        // engine::on-workers-changed), so an id without the per-connection
        // secret must never evict a live worker.
        ensure_default_meter();
        let engine = Engine::new();

        let (tx_old, _rx_old) = mpsc::channel::<Outbound>(8);
        let old_worker = WorkerConnection::new(tx_old);
        engine.worker_registry.register_worker(old_worker.clone());

        let (tx_new, _rx_new) = mpsc::channel::<Outbound>(8);
        let new_worker = WorkerConnection::new(tx_new);
        engine.worker_registry.register_worker(new_worker.clone());

        // Missing token.
        engine
            .router_msg(
                &new_worker,
                &Message::Reattach {
                    previous_worker_id: old_worker.id.to_string(),
                    reattach_token: None,
                },
            )
            .await
            .expect("reattach without token ok");
        assert!(engine.worker_registry.workers.contains_key(&old_worker.id));

        // Wrong token.
        engine
            .router_msg(
                &new_worker,
                &Message::Reattach {
                    previous_worker_id: old_worker.id.to_string(),
                    reattach_token: Some(uuid::Uuid::new_v4().to_string()),
                },
            )
            .await
            .expect("reattach with wrong token ok");
        assert!(engine.worker_registry.workers.contains_key(&old_worker.id));
        assert!(!*old_worker.cleanup_done.borrow());
    }

    #[tokio::test]
    async fn test_reattach_self_garbage_and_unknown_are_noops() {
        ensure_default_meter();
        let engine = Engine::new();

        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());

        // Reattaching to itself is a no-op (it must not evict its own loop).
        engine
            .router_msg(
                &worker,
                &Message::Reattach {
                    previous_worker_id: worker.id.to_string(),
                    reattach_token: Some(worker.reattach_token.to_string()),
                },
            )
            .await
            .expect("self reattach ok");
        assert!(engine.worker_registry.workers.contains_key(&worker.id));

        // Malformed id: ignored, no error, worker untouched.
        engine
            .router_msg(
                &worker,
                &Message::Reattach {
                    previous_worker_id: "not-a-uuid".to_string(),
                    reattach_token: None,
                },
            )
            .await
            .expect("garbage reattach ok");
        assert!(engine.worker_registry.workers.contains_key(&worker.id));

        // Unknown (never-registered) id: ignored, no error.
        engine
            .router_msg(
                &worker,
                &Message::Reattach {
                    previous_worker_id: uuid::Uuid::new_v4().to_string(),
                    reattach_token: None,
                },
            )
            .await
            .expect("unknown reattach ok");
        assert!(engine.worker_registry.workers.contains_key(&worker.id));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_concurrent_replay_and_cleanup_preserves_reregistered_state() {
        // The reconnect race at its real interleaving, exercising the function
        // guard (F2): an old connection's `cleanup_worker` runs concurrently
        // with the new connection's replayed RegisterFunction. The function
        // must end up owned by the new connection.
        ensure_default_meter();

        for _ in 0..50 {
            let engine = Arc::new(Engine::new());

            let (tx_old, _rx_old) = mpsc::channel::<Outbound>(8);
            let old_worker = WorkerConnection::new(tx_old);
            engine.worker_registry.register_worker(old_worker.clone());
            let reg_fn = Message::RegisterFunction {
                publication_id: None,
                id: "raced_fn".to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
                invocation: None,
                args_format: None,
                private: false,
                observable: true,
                observe: None,
                effects: None,
            };
            engine
                .router_msg(&old_worker, &reg_fn)
                .await
                .expect("old fn");

            let (tx_new, _rx_new) = mpsc::channel::<Outbound>(8);
            let new_worker = WorkerConnection::new(tx_new);
            engine.worker_registry.register_worker(new_worker.clone());

            let replay = {
                let engine = engine.clone();
                let new_worker = new_worker.clone();
                let old_worker = old_worker.clone();
                let reg_fn = reg_fn.clone();
                tokio::spawn(async move {
                    // The reconnect replay opens with Reattach — the same first
                    // message the SDK sends — so the engine retires the previous
                    // connection and the registrations below take over on a clean
                    // slate (one live worker per namespace still holds otherwise).
                    engine
                        .router_msg(
                            &new_worker,
                            &Message::Reattach {
                                previous_worker_id: old_worker.id.to_string(),
                                reattach_token: Some(old_worker.reattach_token.to_string()),
                            },
                        )
                        .await
                        .expect("reattach");
                    engine
                        .router_msg(&new_worker, &reg_fn)
                        .await
                        .expect("new fn");
                })
            };
            let cleanup = {
                let engine = engine.clone();
                let old_worker = old_worker.clone();
                tokio::spawn(async move { engine.cleanup_worker(&old_worker).await })
            };
            replay.await.expect("replay task");
            cleanup.await.expect("cleanup task");

            assert!(
                engine
                    .functions
                    .get(crate::protocol::DEFAULT_NAMESPACE, "raced_fn")
                    .is_some(),
                "function must survive concurrent cleanup"
            );
            assert_eq!(
                engine
                    .function_owners
                    .get(&(
                        crate::protocol::DEFAULT_NAMESPACE.to_string(),
                        "raced_fn".to_string()
                    ))
                    .unwrap()
                    .0,
                new_worker.id
            );
        }
    }

    #[tokio::test]
    async fn test_unregister_function_regular_skips_when_owner_hijacked() {
        // UnregisterFunction on the non-invocation path: if worker A was the
        // registered owner but worker B has since claimed the id, A's
        // Unregister must NOT wipe B's live registration. Gate the teardown
        // on `release_function_if_owner` — when the CAS fails, skip silently.
        ensure_default_meter();
        let engine = Engine::new();

        let (tx_a, _rx_a) = mpsc::channel::<Outbound>(8);
        let worker_a = WorkerConnection::new(tx_a);
        engine.worker_registry.register_worker(worker_a.clone());
        engine
            .router_msg(
                &worker_a,
                &Message::RegisterFunction {
                    publication_id: None,
                    id: "reg_hijacked".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: None,
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("A register should succeed");

        // A's connection drops — the fast-restart shape. Ownership is only
        // transferable once the incumbent is out of the registry; a live
        // incumbent is a namespace conflict and B would be rejected instead
        // (see `claim_function`).
        engine.worker_registry.unregister_worker(&worker_a.id);

        let (tx_b, _rx_b) = mpsc::channel::<Outbound>(8);
        let worker_b = WorkerConnection::new(tx_b);
        engine.worker_registry.register_worker(worker_b.clone());
        engine
            .router_msg(
                &worker_b,
                &Message::RegisterFunction {
                    publication_id: None,
                    id: "reg_hijacked".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: None,
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("B register should succeed");

        // Ownership has transferred to B even though A still has the id in
        // its local function_ids set (A's set was not cleared by B's register).
        assert_eq!(
            engine
                .function_owners
                .get(&(
                    crate::protocol::DEFAULT_NAMESPACE.to_string(),
                    "reg_hijacked".to_string(),
                ))
                .expect("owner present")
                .0,
            worker_b.id,
            "owner should be B after hijacking register"
        );

        // A sends a stale UnregisterFunction. Before the gate, this would
        // have called `remove_function_from_engine` and wiped B's live
        // registration.
        engine
            .router_msg(
                &worker_a,
                &Message::UnregisterFunction {
                    id: "reg_hijacked".to_string(),
                },
            )
            .await
            .expect("A's stale unregister should not error");

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "reg_hijacked")
                .is_some(),
            "B's live registration must survive A's stale UnregisterFunction"
        );
        assert_eq!(
            engine
                .function_owners
                .get(&(
                    crate::protocol::DEFAULT_NAMESPACE.to_string(),
                    "reg_hijacked".to_string(),
                ))
                .expect("owner still present")
                .0,
            worker_b.id,
            "owner entry must remain B — gate must not release B's ownership"
        );
    }

    #[tokio::test]
    async fn test_unregister_function_external_skips_when_owner_hijacked() {
        // HTTP-invocation variant of the hijacked-Unregister test. Worker A
        // registers an external function, worker B claims it, then A sends
        // UnregisterFunction. The gate on `release_external_function_if_owner`
        // must abort the teardown before `http_module.unregister_http_function`
        // and `service_registry.remove_function_from_services` run — either
        // would otherwise wipe B's live entries.
        ensure_default_meter();
        let engine = Arc::new(Engine::new());

        let http_functions_config = HttpFunctionsConfig {
            security: SecurityConfig {
                require_https: false,
                block_private_ips: false,
                url_allowlist: vec!["*".to_string()],
            },
        };
        let http_functions_module = HttpFunctionsWorker::create(
            engine.clone(),
            Some(serde_json::to_value(&http_functions_config).expect("serialize config")),
        )
        .await
        .expect("create module");
        http_functions_module
            .initialize()
            .await
            .expect("initialize module");

        let make_msg = || Message::RegisterFunction {
            publication_id: None,
            id: "ext_hijacked".to_string(),
            description: Some("hijacked external".to_string()),
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: Some(HttpInvocationRef {
                url: "http://example.com/hijacked".to_string(),
                method: crate::invocation::method::HttpMethod::Post,
                timeout_ms: Some(30000),
                headers: HashMap::new(),
                auth: None,
            }),
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        };

        let (tx_a, _rx_a) = mpsc::channel::<Outbound>(8);
        let worker_a = WorkerConnection::new(tx_a);
        engine.worker_registry.register_worker(worker_a.clone());
        engine
            .router_msg(&worker_a, &make_msg())
            .await
            .expect("A register should succeed");

        // As above: only a departed incumbent's lease can be taken over.
        engine.worker_registry.unregister_worker(&worker_a.id);

        let (tx_b, _rx_b) = mpsc::channel::<Outbound>(8);
        let worker_b = WorkerConnection::new(tx_b);
        engine.worker_registry.register_worker(worker_b.clone());
        engine
            .router_msg(&worker_b, &make_msg())
            .await
            .expect("B register should succeed");

        assert_eq!(
            engine
                .function_owners
                .get(&(
                    crate::protocol::DEFAULT_NAMESPACE.to_string(),
                    "ext_hijacked".to_string(),
                ))
                .expect("external owner present")
                .0,
            worker_b.id,
            "external owner should be B after hijacking register"
        );
        let http_module = engine
            .service_registry
            .get_service::<HttpFunctionsWorker>("http_functions")
            .expect("http_functions service registered");
        assert!(
            http_module
                .http_functions()
                .contains_key(&(DEFAULT_NAMESPACE.to_string(), "ext_hijacked".to_string()))
        );

        // A's stale UnregisterFunction — A still has the id in its local
        // external_function_ids set. Before the gate, the teardown would
        // have wiped http_module + service_registry entries that now belong
        // to B.
        engine
            .router_msg(
                &worker_a,
                &Message::UnregisterFunction {
                    id: "ext_hijacked".to_string(),
                },
            )
            .await
            .expect("A's stale external unregister should not error");

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "ext_hijacked")
                .is_some(),
            "B's live engine.functions entry must survive A's stale UnregisterFunction"
        );
        assert!(
            http_module
                .http_functions()
                .contains_key(&(DEFAULT_NAMESPACE.to_string(), "ext_hijacked".to_string())),
            "B's http_module entry must survive A's stale UnregisterFunction"
        );
        assert_eq!(
            engine
                .function_owners
                .get(&(
                    crate::protocol::DEFAULT_NAMESPACE.to_string(),
                    "ext_hijacked".to_string(),
                ))
                .expect("external owner still present")
                .0,
            worker_b.id,
            "external owner entry must remain B"
        );
    }

    /// A worker restart that changes a function's invocation kind must not let
    /// the OLD registration's release remove the NEW registration. With two
    /// owner maps this leaked: the old Regular entry lived in `function_owners`
    /// while the new External entry lived in `external_function_owners`, so the
    /// old-kind release matched its own stale entry and could tear down state
    /// the new owner had just written. One `(owner, kind)` map plus a
    /// CAS-on-owner release closes it — after takeover the entry names the new
    /// worker, so the old worker's release predicate no longer matches.
    #[tokio::test]
    async fn release_after_restart_changing_kind_does_not_remove_new_registration() {
        ensure_default_meter();
        let engine = Engine::new();

        // A_old registers `svc::f` as a REGULAR function, then its connection
        // begins teardown (aborted namespace resolution) — the fast-restart
        // window where the incumbent is still in the registry but on its way out.
        let (tx_old, _rx_old) = mpsc::channel::<Outbound>(8);
        let a_old = WorkerConnection::new(tx_old);
        engine.worker_registry.register_worker(a_old.clone());
        engine.begin_namespace_resolution(&a_old);
        engine.resolve_connection_namespace(&a_old, "orders").await;
        engine
            .claim_function("orders", a_old.id, "svc::f")
            .expect("A_old claims the regular function");
        engine.abort_namespace_resolution(&a_old);

        // A_new takes over the SAME id as an EXTERNAL function — allowed because
        // A_old's connection is tearing down.
        let (tx_new, _rx_new) = mpsc::channel::<Outbound>(8);
        let a_new = WorkerConnection::new(tx_new);
        engine.worker_registry.register_worker(a_new.clone());
        engine
            .claim_external_function("orders", a_new.id, "svc::f")
            .expect("A_new takes over as an external function");
        assert_eq!(
            engine
                .function_owners
                .get(&("orders".to_string(), "svc::f".to_string()))
                .expect("owner present")
                .0,
            a_new.id,
            "precondition: A_new is the recorded owner after takeover"
        );

        // A_old's late (regular) release must NOT match — the entry names A_new.
        assert!(
            !engine.release_function_if_owner(&a_old.id, "orders", "svc::f"),
            "A_old's stale release must not fire — it no longer owns the id"
        );
        // The external release path (had A_old been external) is the same CAS.
        assert!(
            !engine.release_external_function_if_owner(&a_old.id, "orders", "svc::f"),
            "A_old's stale external release must not fire either"
        );

        // A_new's registration is intact and still owned by A_new.
        assert_eq!(
            engine
                .function_owners
                .get(&("orders".to_string(), "svc::f".to_string()))
                .expect("A_new's ownership entry must survive A_old's stale release")
                .0,
            a_new.id,
            "owner must remain A_new — the old-kind release must not remove it"
        );
    }

    #[tokio::test]
    async fn test_cleanup_worker_with_pending_invocations() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        engine.worker_registry.register_worker(worker.clone());

        // Add some invocations to the worker
        let inv1 = uuid::Uuid::new_v4();
        let inv2 = uuid::Uuid::new_v4();
        worker.add_invocation(inv1).await;
        worker.add_invocation(inv2).await;

        // Cleanup the worker
        engine.cleanup_worker(&worker).await;

        // Worker should be unregistered
        assert!(!engine.worker_registry.workers.contains_key(&worker.id));
    }

    #[tokio::test]
    async fn test_cleanup_worker_clears_worker_invocation_state() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        engine.worker_registry.register_worker(worker.clone());

        let inv1 = uuid::Uuid::new_v4();
        let inv2 = uuid::Uuid::new_v4();
        worker.add_invocation(inv1).await;
        worker.add_invocation(inv2).await;

        engine.cleanup_worker(&worker).await;

        // Cleanup releases worker-local tracking as well as global waiters.
        assert_eq!(worker.invocation_count().await, 0);
    }

    // =========================================================================
    // Engine state tests
    // =========================================================================

    #[test]
    fn test_engine_new_defaults() {
        ensure_default_meter();
        let engine = Engine::new();

        assert!(
            engine
                .functions
                .get(crate::protocol::DEFAULT_NAMESPACE, "nonexistent")
                .is_none()
        );
        assert!(
            !engine
                .worker_registry
                .workers
                .contains_key(&uuid::Uuid::new_v4())
        );
    }

    // =========================================================================
    // handle_telemetry_frame: MTRC with invalid UTF-8
    // =========================================================================

    #[tokio::test]
    async fn test_handle_telemetry_frame_mtrc_invalid_utf8() {
        ensure_default_meter();
        let peer: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();

        let mut frame = Vec::from(b"MTRC" as &[u8]);
        frame.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x80]);

        let handled = super::handle_telemetry_frame(&frame, &peer).await;
        assert!(
            handled,
            "MTRC frame with invalid UTF-8 should still be handled"
        );
    }

    #[tokio::test]
    async fn test_handle_telemetry_frame_logs_invalid_utf8() {
        ensure_default_meter();
        let peer: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();

        let mut frame = Vec::from(b"LOGS" as &[u8]);
        frame.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x80]);

        let handled = super::handle_telemetry_frame(&frame, &peer).await;
        assert!(
            handled,
            "LOGS frame with invalid UTF-8 should still be handled"
        );
    }

    #[tokio::test]
    async fn test_handle_telemetry_frame_empty_payload() {
        ensure_default_meter();
        let peer: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();

        // Prefix only, no payload - should still be handled but might fail ingestion
        let frame = b"OTLP";
        let handled = super::handle_telemetry_frame(frame, &peer).await;
        assert!(
            handled,
            "OTLP prefix with empty payload should still be handled"
        );
    }

    // ── namespace registration buffering ────────────────────────────────

    fn register_function_msg(id: &str) -> Message {
        Message::RegisterFunction {
            publication_id: None,
            id: id.to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable: true,
            observe: None,
            effects: None,
        }
    }

    /// A worker that declares `namespace: "orders"` sends its
    /// `RegisterFunction` messages before `engine::workers::register` on every
    /// SDK that predates the reorder. The registration must wait for the
    /// namespace rather than land in `default`.
    #[tokio::test]
    async fn registrations_before_the_namespace_is_known_land_in_the_resolved_namespace() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&worker);

        engine
            .router_msg(&worker, &register_function_msg("orders::create"))
            .await
            .expect("buffer register");

        // Nothing is registered yet: the namespace is still unknown.
        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "orders::create")
                .is_none()
        );
        assert!(engine.functions.get("orders", "orders::create").is_none());

        engine.resolve_connection_namespace(&worker, "orders").await;

        assert!(engine.functions.get("orders", "orders::create").is_some());
        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "orders::create")
                .is_none()
        );
        assert!(engine.service_registry.get("orders", "orders").is_some());
        assert!(
            engine
                .service_registry
                .get(DEFAULT_NAMESPACE, "orders")
                .is_none()
        );
    }

    /// The buffer is a queue, not a set: replaying it out of order would
    /// resurrect a function the worker already unregistered.
    #[tokio::test]
    async fn buffered_registrations_drain_in_arrival_order() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&worker);

        for msg in [
            register_function_msg("orders::create"),
            register_function_msg("orders::cancel"),
            Message::UnregisterFunction {
                id: "orders::create".to_string(),
            },
        ] {
            engine.router_msg(&worker, &msg).await.expect("buffer");
        }

        engine.resolve_connection_namespace(&worker, "orders").await;

        // `create` was registered and then unregistered; inverting the drain
        // would leave it alive.
        assert!(engine.functions.get("orders", "orders::create").is_none());
        assert!(engine.functions.get("orders", "orders::cancel").is_some());
    }

    /// Safety net for a hand-rolled client that never sends
    /// `engine::workers::register`: the buffer must not hold registrations
    /// forever.
    #[tokio::test(start_paused = true)]
    async fn registrations_fall_back_to_default_when_the_grace_expires() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&worker);

        engine
            .router_msg(&worker, &register_function_msg("legacy::ping"))
            .await
            .expect("buffer register");

        // Paused time auto-advances only once no task is runnable, so this
        // sleep resumes strictly after the (earlier-deadline) grace timer has
        // fired and its drain has run to completion. No wall-clock time passes.
        tokio::time::sleep(REGISTRATION_NAMESPACE_GRACE + Duration::from_secs(1)).await;

        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "legacy::ping")
                .is_some()
        );
    }

    /// Whichever resolver fires first wins; the loser must be a no-op rather
    /// than a second drain.
    #[tokio::test]
    async fn a_second_resolution_neither_re_drains_nor_moves_the_namespace() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&worker);

        engine
            .router_msg(&worker, &register_function_msg("orders::create"))
            .await
            .expect("buffer register");

        engine.resolve_connection_namespace(&worker, "orders").await;
        // The grace timer firing late must not move the function to `default`
        // nor register it twice.
        engine
            .resolve_connection_namespace(&worker, DEFAULT_NAMESPACE)
            .await;

        assert!(engine.functions.get("orders", "orders::create").is_some());
        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "orders::create")
                .is_none()
        );
    }

    /// Once resolved, a connection stays resolved: later registrations take
    /// the direct path with no buffering.
    #[tokio::test]
    async fn registrations_after_resolution_are_not_buffered() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&worker);

        engine.resolve_connection_namespace(&worker, "orders").await;

        engine
            .router_msg(&worker, &register_function_msg("orders::create"))
            .await
            .expect("register");

        assert!(engine.functions.get("orders", "orders::create").is_some());
    }

    /// Connections that never enter the state machine (in-process workers,
    /// direct `router_msg` callers) must keep registering immediately.
    #[tokio::test]
    async fn registrations_on_an_untracked_connection_are_not_buffered() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        engine
            .router_msg(&worker, &register_function_msg("plain::ping"))
            .await
            .expect("register");

        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "plain::ping")
                .is_some()
        );
    }

    /// `cleanup_worker` must release from the namespace the drain registered
    /// into, not from `default`.
    #[tokio::test]
    async fn cleanup_releases_functions_from_the_resolved_namespace() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&worker);

        engine
            .router_msg(&worker, &register_function_msg("orders::create"))
            .await
            .expect("buffer register");
        engine.resolve_connection_namespace(&worker, "orders").await;
        assert!(engine.functions.get("orders", "orders::create").is_some());

        engine.cleanup_worker(&worker).await;

        assert!(engine.functions.get("orders", "orders::create").is_none());
    }

    #[tokio::test]
    async fn restart_during_publication_routes_to_the_successor_after_cleanup() {
        use futures_util::poll;
        ensure_default_meter();
        let mut engine = Engine::new();
        let (old_tx, _old_rx) = mpsc::channel(8);
        let old = WorkerConnection::new(old_tx);
        let (new_tx, mut new_rx) = mpsc::channel(8);
        let new = WorkerConnection::new(new_tx);
        let resume = Arc::new(tokio::sync::Notify::new());
        engine.pause_after_claim = Some((old.id, resume.clone()));
        let ns = "orders";
        let id = "orders::status";
        let registration = register_function_msg(id);
        for worker in [&old, &new] {
            engine.worker_registry.register_worker(worker.clone());
            engine.begin_namespace_resolution(worker);
            engine.resolve_connection_namespace(worker, ns).await;
        }

        // Pause A after ownership was claimed but before its handler exists.
        let mut first = std::pin::pin!(engine.router_msg(&old, &registration));
        assert!(poll!(&mut first).is_pending());
        assert_eq!(
            engine
                .function_owners
                .get(&(ns.into(), id.into()))
                .unwrap()
                .0,
            old.id
        );
        assert!(engine.functions.get(ns, id).is_none());
        let mut cleanup = std::pin::pin!(engine.cleanup_worker(&old));
        assert!(poll!(&mut cleanup).is_pending());
        assert!(engine.is_connection_tearing_down(&old.id));
        // B is a fresh process, not a reattach. It must not overtake A.
        let mut successor = std::pin::pin!(engine.router_msg(&new, &registration));
        assert!(poll!(&mut successor).is_pending());
        resume.notify_one();
        first.await.unwrap();
        successor.await.unwrap();
        cleanup.await;

        // A correct owner-map entry alone does not prove the handler reaches B.
        let serve = async {
            let msg = new_rx.recv().await.unwrap().into_message().unwrap();
            let Message::InvokeFunction {
                invocation_id: Some(call),
                function_id,
                ..
            } = msg
            else {
                panic!("expected the replacement to receive the call");
            };
            assert_eq!(function_id, id);
            engine.router_msg(&new, &serde_json::from_value(json!({
                "type":"invocationresult", "invocation_id":call, "function_id":id, "result":"replacement"
            })).unwrap()).await.unwrap();
        };
        let call =
            engine.call_with_metadata_ns(crate::engine::Cause::unknown(), ns, id, json!({}), None);
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(call, serve) })
                .await
                .unwrap();
        assert_eq!(result.unwrap(), Some(json!("replacement")));
    }

    #[tokio::test]
    async fn a_registration_resuming_after_cleanup_cannot_publish() {
        use tokio::sync::Notify;
        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        let entered = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        engine.register_function_handler(
            make_request("test::gate"),
            super::Handler::new({
                let entered = entered.clone();
                let resume = resume.clone();
                move |_| {
                    let entered = entered.clone();
                    let resume = resume.clone();
                    async move {
                        entered.notify_one();
                        resume.notified().await;
                        FunctionResult::Success(Some(json!({})))
                    }
                }
            }),
        );
        let (tx, _rx) = mpsc::channel(8);
        let worker =
            WorkerConnection::with_session(tx, session_with_hooks(Some("test::gate"), None));
        engine.worker_registry.register_worker(worker.clone());
        engine.begin_namespace_resolution(&worker);
        let id = "service::late";
        engine
            .router_msg(&worker, &register_function_msg(id))
            .await
            .unwrap();
        let drain = tokio::spawn({
            let engine = engine.clone();
            let worker = worker.clone();
            async move {
                engine
                    .resolve_connection_namespace(&worker, DEFAULT_NAMESPACE)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), engine.cleanup_worker(&worker))
            .await
            .unwrap();
        resume.notify_one();
        assert!(drain.await.unwrap());
        assert!(engine.functions.get(DEFAULT_NAMESPACE, id).is_none());
        assert!(
            !engine
                .function_owners
                .contains_key(&(DEFAULT_NAMESPACE.into(), id.into()))
        );
        assert!(worker.get_function_ids().await.is_empty());
    }

    /// A worker can disconnect while its drain is still running (it dropped
    /// right after sending `engine::workers::register`). `cleanup_worker`
    /// snapshots the function ids it will release up front, so a drain that
    /// keeps going registers functions nobody will ever release: they leak with
    /// `function_owners` pointing at a dead worker. Cleanup aborts the
    /// resolution first to stop that.
    #[tokio::test]
    async fn aborting_a_connection_stops_its_drain_from_registering() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&worker);

        engine
            .router_msg(&worker, &register_function_msg("orders::create"))
            .await
            .expect("buffer register");

        // What `cleanup_worker` does before it snapshots anything.
        engine.abort_namespace_resolution(&worker);

        // The in-flight `engine::workers::register` lands after teardown began.
        engine.resolve_connection_namespace(&worker, "orders").await;

        assert!(
            engine.functions.get("orders", "orders::create").is_none(),
            "a drain must not register into a connection being torn down"
        );
        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "orders::create")
                .is_none()
        );
    }

    /// `aborting_a_connection_stops_its_drain_from_registering` proves the
    /// mechanism; this proves `cleanup_worker` actually *uses* it, and uses it
    /// early enough. Deleting `abort_namespace_resolution` from `cleanup_worker`
    /// must fail a test — otherwise the call site is a no-op nobody notices.
    ///
    /// The naive "cleanup, then resolve" version passes either way, because
    /// cleanup removes the state entry on its way out and an absent entry stops
    /// the drain regardless. So instead this pins cleanup mid-flight, at the
    /// only point where the ordering is observable.
    #[tokio::test]
    async fn cleanup_aborts_the_resolution_before_it_snapshots_functions() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&worker);

        // Deliberately a service registration, not a function one: the drain's
        // `RegisterService` arm writes only to `service_registry`, so it cannot
        // contend for the `function_ids` guard held below. `RegisterFunction`
        // would block in `include_function_id` and hang the test instead of
        // failing it cleanly.
        engine
            .router_msg(
                &worker,
                &Message::RegisterService {
                    id: "svc".to_string(),
                    name: "svc".to_string(),
                    description: None,
                    parent_service_id: None,
                },
            )
            .await
            .expect("buffer register service");

        // Pin `cleanup_worker` at its first await: `get_regular_function_ids`
        // takes a read guard on `function_ids`, so holding the write guard
        // parks the task AFTER `abort_namespace_resolution` and BEFORE the
        // snapshot that decides what to release — exactly the interleaving the
        // abort exists to establish.
        let snapshot_block = worker.function_ids.write().await;

        let cleanup = {
            let engine = engine.clone();
            let worker = worker.clone();
            tokio::spawn(async move { engine.cleanup_worker(&worker).await })
        };

        // Current-thread runtime: yielding hands control to the spawned task,
        // which runs to its first pending await and parks on the guard above.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        // The worker's in-flight `engine::workers::register` lands mid-teardown.
        engine.resolve_connection_namespace(&worker, "orders").await;

        assert!(
            engine.service_registry.get("orders", "svc").is_none(),
            "cleanup must abort the resolution before it snapshots, so a drain \
             racing teardown registers nothing it will not release"
        );

        drop(snapshot_block);
        cleanup.await.expect("cleanup should complete");
    }

    /// The abort must not cost `cleanup_worker` the namespace it needs to
    /// release from — `Aborted` carries it.
    #[tokio::test]
    async fn aborting_preserves_the_resolved_namespace_for_teardown() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&worker);
        engine.resolve_connection_namespace(&worker, "orders").await;

        engine.abort_namespace_resolution(&worker);

        assert_eq!(engine.connection_namespace(&worker), "orders");
    }

    // ── observe messages before the observer registry ─────────────────────

    /// Every observe message a worker can send decodes and is accepted
    /// without side effects or replies, and engine→worker variants echoed
    /// back by a worker are ignored like `WorkerRegistered`.
    #[tokio::test]
    async fn observe_messages_from_a_worker_are_accepted_without_replies() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);

        let frames = [
            r#"{"type":"observe","id":"o-1","source":{"function_id":"orders::archive"},"target":{"function_id":"search::reindex-order"}}"#,
            r#"{"type":"unobserve","id":"o-1"}"#,
            r#"{"type":"observerack","function_id":"cron::on-tick","id":"o-1","revision":1}"#,
            r#"{"type":"invocationsobserved","items":[]}"#,
            r#"{"type":"localinvocationstats","window_ms":10000,"functions":[],"dropped_reports":[]}"#,
            r#"{"type":"observeresult","id":"o-1","state":"active"}"#,
            r#"{"type":"observerstatechanged","id":"o-1","state":"active","fires":0}"#,
            r#"{"type":"functionregistered","id":"f","namespace":"default","revision":0,"local_dispatch":false,"observers":[]}"#,
            r#"{"type":"observerremoved","function_id":"f","namespace":"default","revision":1,"id":"o-1"}"#,
        ];
        for frame in frames {
            let msg: Message = serde_json::from_str(frame).expect(frame);
            engine.router_msg(&worker, &msg).await.expect(frame);
        }

        assert!(rx.try_recv().is_err(), "no replies before observers exist");
        assert!(engine.functions.iter().next().is_none());
    }

    /// `Observe` / `Unobserve` wait behind namespace resolution with the
    /// registrations, in arrival order: an observe and its unobserve sent
    /// before `engine::workers::register` still end disposed, not alive.
    #[tokio::test]
    async fn observe_and_unobserve_wait_for_the_namespace_in_order() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(16);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());
        engine.begin_namespace_resolution(&worker);

        let observe: Message = serde_json::from_value(serde_json::json!({
            "type": "observe",
            "id": "o-buffered",
            "source": { "function_id": "orders::create" },
            "target": { "function_id": "sink::orders" }
        }))
        .unwrap();
        engine
            .router_msg(&worker, &observe)
            .await
            .expect("buffered");
        engine
            .router_msg(
                &worker,
                &Message::Unobserve {
                    id: "o-buffered".to_string(),
                },
            )
            .await
            .expect("buffered");
        assert!(
            engine.observers.is_empty(),
            "nothing applies before the namespace"
        );

        engine.resolve_connection_namespace(&worker, "orders").await;
        assert!(
            engine.observers.get("o-buffered").is_none(),
            "created, then disposed"
        );

        let mut frames = Vec::new();
        while frames.len() < 2 {
            match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
                Ok(Some(Outbound::Protocol(msg))) => frames.push(msg),
                Ok(Some(_)) => {}
                other => panic!("expected two frames, got {frames:?} then {other:?}"),
            }
        }
        assert!(
            matches!(&frames[0], Message::ObserveResult { id, .. } if id == "o-buffered"),
            "{frames:?}"
        );
        assert!(
            matches!(
                &frames[1],
                Message::ObserverStateChanged { id, state, .. }
                    if id == "o-buffered" && *state == crate::protocol::ObserverState::Disposed
            ),
            "{frames:?}"
        );
        engine.cancel_namespace_grace_timer(&worker.id);
    }

    fn session_with_hooks(
        function_hook: Option<&str>,
        observer_hook: Option<&str>,
    ) -> crate::workers::worker::rbac_session::Session {
        use crate::workers::worker::{
            WorkerManagerConfig, rbac_config::RbacConfig, rbac_session::Session,
        };
        Session {
            engine: Arc::new(Engine::new()),
            config: Arc::new(WorkerManagerConfig {
                rbac: Some(RbacConfig {
                    auth_function_id: None,
                    expose_functions: vec![
                        crate::workers::worker::rbac_config::FunctionFilter::match_pattern("*"),
                    ],
                    on_function_registration_function_id: function_hook.map(str::to_string),
                    on_observer_registration_function_id: observer_hook.map(str::to_string),
                }),
                ..WorkerManagerConfig::default()
            }),
            ip_address: "127.0.0.1".to_string(),
            session_id: uuid::Uuid::new_v4(),
            namespaces: Default::default(),
            allowed_functions: vec![],
            forbidden_functions: vec![],
            allow_function_registration: true,
            context: serde_json::json!({ "tenant": "acme" }),
            function_registration_prefix: None,
            fx_seal: None,
            standing: Default::default(),
        }
    }

    fn register_hook(engine: &Engine, id: &str, answer: serde_json::Value) {
        engine.register_function_handler(
            super::RegisterFunctionRequest {
                function_id: id.to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
            super::Handler::new(move |_input| {
                let answer = answer.clone();
                async move { FunctionResult::Success(Some(answer)) }
            }),
        );
    }

    async fn next_protocol_frame(rx: &mut mpsc::Receiver<Outbound>) -> Message {
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
                Ok(Some(Outbound::Protocol(msg))) => return msg,
                Ok(Some(_)) => continue,
                other => panic!("no frame: {other:?}"),
            }
        }
    }

    /// `on_observer_registration_function_id`: an object answer rewrites the
    /// observer, anything else denies it.
    #[tokio::test]
    async fn the_observer_registration_hook_rewrites_or_denies() {
        ensure_default_meter();
        let engine = Engine::new();
        register_hook(
            &engine,
            "rbac::observer-hook",
            serde_json::json!({ "target_function_id": "acme::audit" }),
        );
        register_hook(
            &engine,
            "rbac::observer-deny",
            serde_json::Value::Bool(false),
        );

        let observe: Message = serde_json::from_value(serde_json::json!({
            "type": "observe",
            "id": "o-hooked",
            "source": { "function_id": "orders::create" },
            "target": { "function_id": "audit::write" }
        }))
        .unwrap();

        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::with_session(
            tx,
            session_with_hooks(None, Some("rbac::observer-hook")),
        );
        engine.worker_registry.register_worker(worker.clone());
        engine.router_msg(&worker, &observe).await.expect("handled");
        let reply = next_protocol_frame(&mut rx).await;
        assert!(
            matches!(&reply, Message::ObserveResult { error: None, .. }),
            "{reply:?}"
        );
        let observer = engine.observers.get("o-hooked").expect("created");
        assert_eq!(observer.target.1, "acme::audit", "rewritten by the hook");

        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let denied = WorkerConnection::with_session(
            tx,
            session_with_hooks(None, Some("rbac::observer-deny")),
        );
        engine.worker_registry.register_worker(denied.clone());
        let mut other = observe.clone();
        if let Message::Observe { id, .. } = &mut other {
            *id = "o-denied".to_string();
        }
        engine.router_msg(&denied, &other).await.expect("handled");
        match next_protocol_frame(&mut rx).await {
            Message::ObserveResult {
                error: Some(error), ..
            } => assert_eq!(error.code, crate::protocol::FORBIDDEN),
            other => panic!("expected a FORBIDDEN observeresult, got {other:?}"),
        }
        assert!(engine.observers.get("o-denied").is_none());
    }

    #[tokio::test]
    async fn oversized_invoke_completes_caller_and_cleans_caller_and_target_state() {
        ensure_default_meter();
        let engine = Engine::new();
        let (caller_tx, _caller_rx) = mpsc::channel::<Outbound>(8);
        let caller = WorkerConnection::new(caller_tx);
        engine.worker_registry.register_worker(caller.clone());
        let (target_tx, mut target_rx) = mpsc::channel::<Outbound>(8);
        let target = WorkerConnection::new(target_tx);
        let invocation_id = uuid::Uuid::new_v4();
        caller.add_invocation(invocation_id).await;
        target.add_invocation(invocation_id).await;
        let handler: std::sync::Arc<crate::function::HandlerFn> =
            std::sync::Arc::new(|_, _, _, _| Box::pin(async { FunctionResult::Deferred }));
        let invocation_task = {
            let engine = engine.clone();
            let caller = caller.clone();
            tokio::spawn(async move {
                engine
                    .invocations
                    .handle_invocation_with_handler(
                        Some(invocation_id),
                        Some(&caller),
                        "caller::fn".into(),
                        "default",
                        serde_json::json!({}),
                        handler,
                        None,
                        None,
                        None,
                        None,
                        crate::observer::InvocationCtx::engine_internal_at(0),
                        None,
                    )
                    .await
            })
        };
        tokio::task::yield_now().await;
        assert_eq!(caller.invocation_count().await, 1);
        caller.receive_message_limit.store(1024, Ordering::Relaxed);
        target.receive_message_limit.store(1024, Ordering::Relaxed);
        let invoke = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: Some(invocation_id),
            function_id: "target::fn".into(),
            data: serde_json::json!({ "payload": "x".repeat(4096) }),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            observe_depth: None,
            caller: None,
            activation: None,
        };

        assert!(
            engine
                .guard_outbound(
                    &target,
                    invoke.clone(),
                    serde_json::to_string(&invoke).unwrap()
                )
                .await
                .is_none()
        );
        let caller_result = tokio::time::timeout(Duration::from_millis(100), invocation_task)
            .await
            .expect("caller completes promptly")
            .expect("invocation task");
        assert_eq!(
            caller_result.unwrap().unwrap_err().code,
            "payload_too_large"
        );
        assert_eq!(caller.invocation_count().await, 0);
        assert_eq!(target.invocation_count().await, 0);
        assert!(
            target_rx.try_recv().is_err(),
            "oversized invoke is not queued to the target"
        );
        let next = Message::WorkerRegistered {
            worker_id: caller.id.to_string(),
            reattach_token: None,
            features: Vec::new(),
        };
        assert!(
            engine
                .guard_outbound(&caller, next.clone(), serde_json::to_string(&next).unwrap())
                .await
                .is_some()
        );
    }

    /// An observer activation larger than its target worker accepts is not
    /// sent, and the target never sees the event: the observer counts a
    /// `TOO_LARGE` drop, not the target's error. A target that answers
    /// `payload_too_large` itself (its result was too large) still counts as
    /// `TARGET_ERROR`.
    #[tokio::test]
    async fn an_activation_too_large_for_its_target_is_a_too_large_drop() {
        use crate::observer::events::test_support;

        ensure_default_meter();
        let engine = Arc::new(Engine::new());
        engine.register_function_handler(
            make_request("test::src"),
            crate::engine::Handler::new(|input: serde_json::Value| async move {
                FunctionResult::Success(Some(input))
            }),
        );
        let (target_tx, mut target_rx) = mpsc::channel::<Outbound>(8);
        let target = WorkerConnection::new(target_tx);
        engine.worker_registry.register_worker(target.clone());
        engine
            .router_msg(
                &target,
                &Message::RegisterFunction {
                    publication_id: None,
                    id: "test::far".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                    invocation: None,
                    args_format: None,
                    private: false,
                    observable: true,
                    observe: None,
                    effects: None,
                },
            )
            .await
            .expect("register the target");
        target.receive_message_limit.store(1024, Ordering::Relaxed);
        let (watcher, _socket) = test_support::worker(&engine);
        test_support::observe_request(
            &engine,
            &watcher,
            test_support::request("obs", "test::src", "test::far", None),
        )
        .await;

        // What the target connection's writer does with the next activation.
        async fn next_activation(
            engine: &Engine,
            target: &WorkerConnection,
            rx: &mut mpsc::Receiver<Outbound>,
        ) -> Option<(Message, String)> {
            loop {
                let outbound = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .expect("an activation")
                    .expect("open");
                match outbound {
                    Outbound::Protocol(msg @ Message::InvokeFunction { .. }) => {
                        let serialized = serde_json::to_string(&msg).unwrap();
                        return engine.guard_outbound(target, msg, serialized).await;
                    }
                    // An activation for a worker connection comes encoded.
                    Outbound::Invoke {
                        invocation_id,
                        frame,
                    } => {
                        return engine
                            .guard_invoke_frame(target, invocation_id, frame)
                            .await
                            .map(|frame| {
                                let text = frame.into_text();
                                (serde_json::from_str(&text).unwrap(), text)
                            });
                    }
                    _ => {}
                }
            }
        }
        let info = |engine: &Engine| engine.observers.get_info(engine, None, "obs").unwrap();
        let settled = |engine: &Engine, drops: u64, failures: u64| {
            let info = info(engine);
            info.dropped.get("TOO_LARGE").copied().unwrap_or(0) == drops
                && info.activation_failures.values().sum::<u64>() == failures
        };

        engine
            .call(
                crate::engine::Cause::unknown(),
                "test::src",
                json!({ "big": "x".repeat(4096) }),
            )
            .await
            .unwrap();
        assert!(
            next_activation(&engine, &target, &mut target_rx)
                .await
                .is_none(),
            "not sent"
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while !settled(&engine, 1, 0) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("a TOO_LARGE drop, not a failure");

        engine
            .call(
                crate::engine::Cause::unknown(),
                "test::src",
                json!({ "small": 1 }),
            )
            .await
            .unwrap();
        let Some((Message::InvokeFunction { invocation_id, .. }, _)) =
            next_activation(&engine, &target, &mut target_rx).await
        else {
            panic!("a small activation is sent");
        };
        engine
            .router_msg(
                &target,
                &Message::InvocationResult {
                    invocation_id: invocation_id.expect("an activation carries an id"),
                    function_id: "test::far".to_string(),
                    result: None,
                    error: Some(payload_too_large_error(70_000_000, 67_108_864, false)),
                    traceparent: None,
                    baggage: None,
                    matched: None,
                    delivered: false,
                },
            )
            .await
            .expect("the target answers");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !settled(&engine, 1, 1) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the target's own error");
        assert_eq!(
            info(&engine).activation_failures.get("TARGET_ERROR"),
            Some(&1)
        );
    }

    #[tokio::test]
    async fn oversized_invocation_result_is_replaced_by_correlated_error() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        worker.receive_message_limit.store(2048, Ordering::Relaxed);
        let invocation_id = uuid::Uuid::new_v4();
        let msg = Message::InvocationResult {
            invocation_id,
            function_id: "target::fn".into(),
            result: Some(serde_json::json!({ "payload": "x".repeat(4096) })),
            error: None,
            traceparent: None,
            baggage: None,
            matched: None,
            delivered: false,
        };

        let (fallback, fallback_payload) = engine
            .guard_outbound(&worker, msg.clone(), serde_json::to_string(&msg).unwrap())
            .await
            .expect("fallback error");
        assert!(fallback_payload.len() <= 2048);
        match fallback {
            Message::InvocationResult {
                invocation_id: actual_id,
                function_id,
                result,
                error,
                ..
            } => {
                assert_eq!(actual_id, invocation_id);
                assert_eq!(function_id, "target::fn");
                assert!(result.is_none());
                assert_eq!(error.expect("error").code, "payload_too_large");
            }
            other => panic!("expected InvocationResult fallback, got {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "fallback is returned to the single writer"
        );
    }

    #[tokio::test]
    async fn outbound_at_limit_is_unchanged_and_other_oversized_is_dropped() {
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        let message = Message::WorkerRegistered {
            worker_id: worker.id.to_string(),
            reattach_token: None,
            features: Vec::new(),
        };
        let exact_size = serde_json::to_string(&message).unwrap().len();
        worker
            .receive_message_limit
            .store(exact_size, Ordering::Relaxed);
        let (at_limit, serialized) = engine
            .guard_outbound(
                &worker,
                message.clone(),
                serde_json::to_string(&message).unwrap(),
            )
            .await
            .expect("in-limit message is accepted");
        assert!(matches!(at_limit, Message::WorkerRegistered { .. }));
        assert_eq!(serialized.len(), exact_size);

        worker.receive_message_limit.store(1, Ordering::Relaxed);
        assert!(
            engine
                .guard_outbound(
                    &worker,
                    message.clone(),
                    serde_json::to_string(&message).unwrap()
                )
                .await
                .is_none()
        );
    }

    #[test]
    fn oversized_error_text_and_message_type_are_stable() {
        let error = payload_too_large_error(20, 16, true);
        assert_eq!(error.code, "payload_too_large");

        assert_eq!(
            error.message,
            "Serialized JSON envelope is 20 bytes; target worker accepts up to 16 bytes. It did not declare large-messages.v1 (SDK 0.25.0 or later), and the version it reports is older than 0.24.5 or unknown. Upgrade the target worker SDK to 0.25.0 or later, or use streams: https://iii.dev/docs/creating-workers/streaming#payload-size"
        );
        assert_eq!(
            protocol_message_type(&Message::WorkerRegistered {
                worker_id: "id".into(),
                reattach_token: None,
                features: Vec::new(),
            }),
            "other"
        );
    }

    #[tokio::test]
    async fn sdk_0245_worker_never_receives_envelopes_over_64_mib() {
        ensure_default_meter();
        let registry = crate::worker_connections::WorkerConnectionRegistry::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(1);
        let worker = WorkerConnection::new(tx);
        let worker_id = worker.id;
        registry.register_worker(worker.clone());
        registry.update_worker_metadata(
            &worker_id,
            "rust".into(),
            Some("0.24.5".into()),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            worker.receive_message_limit.load(Ordering::Relaxed),
            crate::workers::worker::MAX_JSON_MESSAGE_BYTES
        );

        let invocation_id = uuid::Uuid::new_v4();
        let message = Message::InvocationResult {
            invocation_id,
            function_id: "target::fn".into(),
            result: Some(
                serde_json::json!({ "payload": "x".repeat(crate::workers::worker::MAX_JSON_MESSAGE_BYTES) }),
            ),
            error: None,
            traceparent: None,
            baggage: None,
            matched: None,
            delivered: false,
        };
        let serialized = serde_json::to_string(&message).expect("serialize oversized result");
        assert!(serialized.len() > crate::workers::worker::MAX_JSON_MESSAGE_BYTES);

        let (fallback, _payload) = Engine::new()
            .guard_outbound(&worker, message, serialized)
            .await
            .expect("correlated error fallback");
        assert!(matches!(
            fallback,
            Message::InvocationResult { invocation_id: actual, result: None, error: Some(error), .. }
                if actual == invocation_id && error.code == "payload_too_large" && error.message.contains("67108864 bytes")
        ));
        assert!(
            rx.try_recv().is_err(),
            "fallback is returned to the sole writer"
        );
    }

    // ── Removed messages and function options (observe v2) ────────────────

    fn fixture_frame(name: &str) -> Message {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../sdk/fixtures/protocol/observe")
            .join(format!("{name}.json"));
        serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect(name)
    }

    /// Each removed message type is dropped with one warning per connection,
    /// whatever the number of frames, and nothing is answered.
    #[tokio::test]
    async fn removed_frames_are_dropped_with_one_warning_per_type() {
        ensure_default_meter();
        // A subscriber keeps the shared warn callsite enabled for the capturing tests.
        let (_guard, _logs) = crate::deprecation::test_support::capture();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        let peer: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        for _ in 0..2 {
            for (message_type, _) in super::REMOVED_MESSAGES {
                let frame = serde_json::json!({
                    "type": message_type,
                    "id": "t-1",
                    "trigger_type": "cron",
                    "function_id": "reports::daily",
                    "config": {}
                })
                .to_string();
                let error = serde_json::from_str::<Message>(&frame).expect_err("not a message");
                engine
                    .undecodable_frame(&worker, peer, frame.as_bytes(), &error)
                    .await;
            }
        }
        assert!(rx.try_recv().is_err(), "dropped, never answered");
        for index in 0..super::REMOVED_MESSAGES.len() {
            assert!(
                !worker.first_removed_message(index),
                "warned once already for type {index}"
            );
        }
        let other = WorkerConnection::new(mpsc::channel::<Outbound>(1).0);
        assert!(other.first_removed_message(0), "per connection");
    }

    /// The dropped-frame warning names the worker, its SDK and the command
    /// that updates it.
    #[tokio::test(flavor = "current_thread")]
    async fn removed_frame_warning_names_worker_and_update_hint() {
        ensure_default_meter();
        let (_guard, logs) = crate::deprecation::test_support::capture();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());
        engine.worker_registry.update_worker_metadata(
            &worker.id,
            "node".into(),
            Some("0.25.4".into()),
            Some("cron".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let peer: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        let frame = serde_json::json!({ "type": "registertrigger", "id": "t-1" }).to_string();
        let error = serde_json::from_str::<Message>(&frame).expect_err("not a message");
        engine
            .undecodable_frame(&worker, peer, frame.as_bytes(), &error)
            .await;
        let logs = logs.contents();
        assert!(
            logs.contains("from worker cron (node SDK 0.25.4)"),
            "{logs}"
        );
        assert!(
            logs.contains("run compose::update worker=cron@latest"),
            "{logs}"
        );
    }

    /// The debug log exposes call content only for known, observable functions.
    #[tokio::test(flavor = "current_thread")]
    async fn the_debug_log_hides_the_calls_of_a_function_that_is_not_observable() {
        ensure_default_meter();
        // With just one registered dispatch, tracing caches interest from the first
        // thread to hit a callsite. Another router test may have no subscriber.
        // Keep a second dispatch alive (not installed) so both interests are used.
        let _other_dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let (_guard, logs) = crate::deprecation::test_support::capture_at(tracing::Level::DEBUG);
        let engine = Engine::new();
        let (tx, mut host_rx) = mpsc::channel::<Outbound>(8);
        let host = WorkerConnection::new(tx);
        engine.begin_namespace_resolution(&host);
        engine.resolve_connection_namespace(&host, "orders").await;
        engine.cancel_namespace_grace_timer(&host.id);
        let registration = |id: &str, observable| Message::RegisterFunction {
            publication_id: None,
            id: id.to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            invocation: None,
            args_format: None,
            private: false,
            observable,
            observe: None,
            effects: None,
        };
        for (id, observable) in [("vault::read-secret", false), ("orders::echo", true)] {
            engine
                .router_msg_owned(&host, registration(id, observable))
                .await
                .unwrap();
        }
        let (tx, mut prefixed_rx) = mpsc::channel::<Outbound>(8);
        let prefixed = WorkerConnection::with_session(tx, session_with_prefix("tenant"));
        engine
            .router_msg_owned(&prefixed, registration("read-secret", false))
            .await
            .unwrap();
        let (tx, mut caller_rx) = mpsc::channel::<Outbound>(8);
        let caller = WorkerConnection::new(tx);

        for (namespace, function_id, local_id, shown) in [
            (
                "orders",
                "vault::read-secret",
                Some("vault::read-secret"),
                false,
            ),
            ("orders", "orders::echo", Some("orders::echo"), true),
            ("orders", "orders::never-registered", None, false),
            (
                DEFAULT_NAMESPACE,
                "tenant::read-secret",
                Some("read-secret"),
                false,
            ),
        ] {
            for failed in [false, true] {
                let start = logs.contents().len();
                let request = uuid::Uuid::new_v4();
                let input = format!("sample-input-{function_id}");
                let output = format!("sample-answer-{function_id}");
                let call = serde_json::from_value(json!({
                    "type": "invokefunction", "invocation_id": request,
                    "namespace": namespace, "function_id": function_id, "data": {"sample": input}
                }))
                .unwrap();
                engine.router_msg_owned(&caller, call).await.unwrap();

                // Only an answer correlated with a real delivery reaches the result log.
                // A missing registration has no delivery; its unsolicited reply is ignored.
                let (responder, id, echoed) = if let Some(local_id) = local_id {
                    let (peer, rx) = if namespace == DEFAULT_NAMESPACE {
                        (&prefixed, &mut prefixed_rx)
                    } else {
                        (&host, &mut host_rx)
                    };
                    let Message::InvokeFunction {
                        invocation_id: Some(id),
                        function_id: echoed,
                        ..
                    } = next_protocol_frame(rx).await
                    else {
                        panic!("expected a delivery for {function_id}");
                    };
                    assert_eq!(echoed, local_id);
                    (peer, id, echoed)
                } else {
                    (&host, request, function_id.to_owned())
                };
                let reply = Message::InvocationResult {
                    invocation_id: id,
                    function_id: echoed,
                    result: (!failed).then(|| json!({"sample": output})),
                    error: failed.then(|| crate::protocol::ErrorBody::new("sample", &output)),
                    traceparent: None,
                    baggage: None,
                    matched: None,
                    delivered: false,
                };
                engine.router_msg_owned(responder, reply).await.unwrap();
                assert!(matches!(next_protocol_frame(&mut caller_rx).await,
                    Message::InvocationResult { invocation_id, error, .. } if invocation_id == request && error.is_some() == (failed || local_id.is_none())));

                let captured = logs.contents();
                let event = &captured[start..];
                assert_eq!(event.contains(&input), shown, "input: {function_id}");
                assert_eq!(event.contains(&output), shown, "answer: {function_id}");
                if !shown {
                    assert!(
                        event.contains(r#"payload="<not observable>""#),
                        "input mask: {function_id}"
                    );
                    if local_id.is_some() {
                        assert!(
                            event.contains(r#"result="<not observable>""#),
                            "result mask: {function_id}"
                        );
                    }
                }
            }
        }
    }

    /// The worker's name and SDK reach the registry after the removed frame is
    /// read: the one warning waits for the namespace to resolve.
    #[tokio::test(flavor = "current_thread")]
    async fn removed_frame_warning_waits_for_worker_metadata() {
        ensure_default_meter();
        let (_guard, logs) = crate::deprecation::test_support::capture();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());
        engine.begin_namespace_resolution(&worker);
        let peer: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        let frame = serde_json::json!({ "type": "registertrigger", "id": "t-1" }).to_string();
        let error = serde_json::from_str::<Message>(&frame).expect_err("not a message");
        for _ in 0..2 {
            engine
                .undecodable_frame(&worker, peer, frame.as_bytes(), &error)
                .await;
        }
        assert!(logs.contents().is_empty(), "held back while pending");
        engine.worker_registry.update_worker_metadata(
            &worker.id,
            "node".into(),
            Some("0.25.4".into()),
            Some("cron".into()),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        assert!(
            engine
                .resolve_connection_namespace(&worker, "default")
                .await
        );
        let logs = logs.contents();
        assert_eq!(logs.lines().count(), 1, "{logs}");
        assert!(
            logs.contains("from worker cron (node SDK 0.25.4)"),
            "{logs}"
        );
        assert!(
            logs.contains("run compose::update worker=cron@latest"),
            "{logs}"
        );
        assert!(logs.contains("`registertrigger`"), "{logs}");
        assert!(logs.contains("replacement="), "{logs}");
    }

    /// An in-process miss for an id registered in another namespace does not
    /// claim the worker is not running.
    #[tokio::test]
    async fn in_process_miss_skips_migration_message_when_registered_elsewhere() {
        ensure_default_meter();
        let engine = Engine::new();
        let function = crate::function::Function {
            handler: Arc::new(|_, _, _, _| Box::pin(async { FunctionResult::Success(None) })),
            encoded_handler: None,
            _function_id: "stream::set".into(),
            _description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            effects: None,
        };
        engine
            .functions
            .register_function_ns("other", "stream::set".into(), function);
        let Err(error) = engine.internal_function_handler("default", "stream::set") else {
            panic!("expected a miss");
        };
        assert_eq!(
            error.message,
            "Function stream::set not found in namespace default"
        );
    }

    /// A 0.25 SDK's `observe: { delivery: owner }` is refused with
    /// `UNSUPPORTED`; only that registration, which leaves nothing behind.
    #[tokio::test]
    async fn an_owner_delivered_registration_is_unsupported() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine
            .router_msg(&worker, &fixture_frame("registerfunction-v1-owner"))
            .await
            .unwrap();
        let Message::RegistrationRejected {
            code,
            namespace,
            function_id,
            owner_worker_id,
            ..
        } = next_protocol_frame(&mut rx).await
        else {
            panic!("a rejection");
        };
        assert_eq!(code, "UNSUPPORTED");
        assert_eq!(namespace, DEFAULT_NAMESPACE);
        assert_eq!(function_id.as_deref(), Some("cron::on-tick"));
        assert!(owner_worker_id.is_empty());
        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "cron::on-tick")
                .is_none()
        );
    }

    /// `observe: { delivery: auto, allow: false }` registers the function as
    /// `observable: false`; top-level `observable: false` does the same.
    #[tokio::test]
    async fn allow_false_registers_a_function_that_is_not_observable() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        for fixture in [
            "registerfunction-v1-not-observable",
            "registerfunction-not-observable",
        ] {
            engine
                .router_msg(&worker, &fixture_frame(fixture))
                .await
                .unwrap();
            assert!(
                engine
                    .functions
                    .get(DEFAULT_NAMESPACE, "vault::read-secret")
                    .is_some(),
                "{fixture}"
            );
            assert!(
                !engine
                    .observers
                    .options(DEFAULT_NAMESPACE, "vault::read-secret")
                    .observable,
                "{fixture}"
            );
        }
    }

    /// An `args_format` that is not a JSON Schema refuses the registration
    /// with `INVALID_ARGS_FORMAT`.
    #[tokio::test]
    async fn an_invalid_args_format_refuses_the_registration() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, mut rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        let msg: Message = serde_json::from_value(serde_json::json!({
            "type": "registerfunction",
            "id": "queue::on-message",
            "args_format": { "type": "not-a-type" }
        }))
        .unwrap();
        engine.router_msg(&worker, &msg).await.unwrap();
        let Message::RegistrationRejected { code, .. } = next_protocol_frame(&mut rx).await else {
            panic!("a rejection");
        };
        assert_eq!(code, "INVALID_ARGS_FORMAT");
        assert!(
            engine
                .functions
                .get(DEFAULT_NAMESPACE, "queue::on-message")
                .is_none()
        );
    }

    /// Top-level `args_format` and `private` are the registration's options:
    /// a private function is called by its host only, and its options go
    /// with the registration.
    #[tokio::test]
    async fn function_options_go_with_the_registration() {
        ensure_default_meter();
        let engine = Engine::new();
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::new(tx);
        engine.worker_registry.register_worker(worker.clone());
        engine
            .router_msg(&worker, &fixture_frame("registerfunction-private"))
            .await
            .unwrap();
        let options = engine.observers.options(DEFAULT_NAMESPACE, "cron::on-tick");
        assert!(options.private && options.observable);
        assert!(options.args_format.is_some());
        assert!(
            engine
                .observers
                .route(DEFAULT_NAMESPACE, "cron::on-tick", Some(worker.id))
                .is_ok()
        );
        assert_eq!(
            engine
                .call(
                    crate::engine::Cause::unknown(),
                    "cron::on-tick",
                    serde_json::json!({})
                )
                .await
                .unwrap_err()
                .code,
            crate::protocol::FORBIDDEN,
            "the engine is not the host"
        );

        engine
            .router_msg(
                &worker,
                &Message::UnregisterFunction {
                    id: "cron::on-tick".to_string(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            engine.observers.options(DEFAULT_NAMESPACE, "cron::on-tick"),
            crate::observer::FunctionOptions::default()
        );
    }

    /// `on_function_registration_function_id` gets the registration's
    /// `private`, `observable` and `args_format`, and an answer that carries
    /// any of them replaces it.
    #[tokio::test]
    async fn the_function_registration_hook_sees_and_replaces_the_options() {
        ensure_default_meter();
        let engine = Engine::new();
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<serde_json::Value>();
        engine.register_function_handler(
            super::RegisterFunctionRequest {
                function_id: "rbac::function-hook".to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
            super::Handler::new(move |input: serde_json::Value| {
                let input_tx = input_tx.clone();
                async move {
                    let _ = input_tx.send(input.clone());
                    FunctionResult::Success(Some(serde_json::json!({
                        "function_id": input["function_id"],
                        "private": true,
                        "observable": false,
                        "args_format": { "type": "object" }
                    })))
                }
            }),
        );
        let (tx, _rx) = mpsc::channel::<Outbound>(8);
        let worker = WorkerConnection::with_session(
            tx,
            session_with_hooks(Some("rbac::function-hook"), None),
        );
        engine
            .router_msg(&worker, &fixture_frame("registerfunction"))
            .await
            .unwrap();

        let input = input_rx.recv().await.expect("the hook ran");
        assert_eq!(input["private"], false);
        assert_eq!(input["observable"], true);
        assert!(input.get("args_format").is_none(), "absent when not set");
        let options = engine
            .observers
            .options(DEFAULT_NAMESPACE, "orders::archive");
        assert!(options.private && !options.observable);
        assert_eq!(
            options.args_format,
            Some(serde_json::json!({ "type": "object" }))
        );

        // A registration that sets them hands them over as it set them.
        let frame = fixture_frame("registerfunction-private");
        let Message::RegisterFunction {
            args_format: Some(args_format),
            ..
        } = &frame
        else {
            panic!("the fixture sets args_format");
        };
        engine.router_msg(&worker, &frame).await.unwrap();
        let input = input_rx.recv().await.expect("the hook ran");
        assert_eq!(input["function_id"], "cron::on-tick");
        assert_eq!(input["private"], true);
        assert_eq!(input["observable"], true);
        assert_eq!(&input["args_format"], args_format, "sent when set");
    }
}
