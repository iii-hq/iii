// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::sync::Arc;

use dashmap::DashMap;
use opentelemetry::KeyValue;
use serde_json::Value;
use tokio::sync::oneshot::{self, error::RecvError};
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use uuid::Uuid;

use crate::telemetry::SpanExt;

use crate::{
    function::{EncodedHandler, Function, FunctionResult, HandlerFn},
    observer::{HostDelivery, InvocationCtx, ObserverRegistry},
    protocol::ErrorBody,
    worker_connections::WorkerConnection,
    workers::observability::metrics::{InvocationOutcome, MetricsAccumulator, get_engine_metrics},
    workers::worker::rbac_session::Session,
};

pub mod auth;
pub(crate) mod caller_stamp;
pub mod encoded;
mod forward;
pub(crate) use forward::Forward;
pub use forward::ReplyTo;
pub mod http_function;
pub mod http_invoker;
pub mod method;
pub mod signature;
pub use iii_engine_base::url_validator;

// Keep the handler snapshot until its callback returns, and transfer the payload
// to it even when dispatch subsequently waits for a deferred worker response.
async fn call_handler_with_metadata(
    handler: Arc<HandlerFn>,
    invocation_id: Option<Uuid>,
    data: Value,
    session: Option<Arc<Session>>,
    metadata: Option<Arc<Value>>,
) -> FunctionResult<Option<Value>, ErrorBody> {
    handler(invocation_id, data, session, metadata).await
}

/// What a call runs, with its input.
pub(crate) enum Dispatch {
    /// `handler`, with `body`.
    Value {
        handler: Arc<HandlerFn>,
        body: Value,
    },
    /// A handler that sends its input on as JSON text (a worker connection),
    /// with the input already encoded: an observer activation's argument,
    /// which shares the event's encoded payloads with its other activations.
    Encoded {
        handler: Arc<EncodedHandler>,
        /// The publication identity of this encoded handler, resolved alongside it.
        registration: Arc<HandlerFn>,
        body: encoded::EncodedJson,
    },
}

/// How a routed call ended: the executor's answer and, from a host that
/// declared `observe.v2`, how its observers are delivered.
#[derive(Debug)]
pub struct Completion {
    pub result: Result<Option<Value>, ErrorBody>,
    /// Set when the answering connection declared `observe.v2`: whether its
    /// match hook narrowed the call's observers, or its deliver hook
    /// delivered the call (decision 55).
    pub delivered: Option<HostDelivery>,
}

impl From<Result<Option<Value>, ErrorBody>> for Completion {
    /// A result that is no host's answer: the engine stopped the call, or did
    /// not send it.
    fn from(result: Result<Option<Value>, ErrorBody>) -> Self {
        Self {
            result,
            delivered: None,
        }
    }
}

pub struct Invocation {
    pub(crate) generation: u64,
    fx: Option<crate::fx::context::FxDelivery>,
    observer_set: Option<Arc<crate::observer::ActiveSet>>,
    observer_delivery: Option<Arc<DeliveryIndex>>,
    pub id: Uuid,
    pub function_id: String,
    pub worker_id: Option<Uuid>,
    pub reply: ReplyTo,
    /// W3C traceparent for distributed tracing context
    pub traceparent: Option<String>,
    /// W3C baggage for cross-cutting context propagation
    pub baggage: Option<String>,
}

type Invocations = Arc<DashMap<Uuid, Invocation>>;

// The worker handler is selected indirectly. Capture the actual executor only
// when it commits the send, not by looking up a possibly replaced registration.
#[derive(Default)]
pub(crate) struct DeliveryIndex {
    invocation_id: Uuid,
    pub(crate) generation: u64,
    pub(crate) executor: std::sync::OnceLock<WorkerConnection>,
    refusal: std::sync::OnceLock<DeliveryRefusal>,
}

/// Engine-only provenance. A callback result or a worker reply cannot set it
/// just by using the same error code.
#[derive(Clone, Copy)]
pub(crate) enum DeliveryRefusal {
    FxDenied,
    Oversize(Uuid),
}

#[derive(Default)]
pub(crate) struct ObserverDelivery {
    pub(crate) refusal: Option<DeliveryRefusal>,
}

/// Call at the transport guard, before returning its original error.
pub(crate) fn mark_fx_delivery_denied(invocation_id: Option<Uuid>) {
    let _ = DELIVERY_INDEX.try_with(|index| {
        if invocation_id == Some(index.invocation_id) {
            let _ = index.refusal.set(DeliveryRefusal::FxDenied);
        }
    });
}
tokio::task_local! { pub(crate) static DELIVERY_INDEX: Arc<DeliveryIndex>; }

#[derive(Clone, Copy)]
pub(crate) enum RoutedInvocationId {
    Requested(Uuid),
    Generated(Uuid),
}

/// Runs one time for a call, where the engine lets it through to the handler or refuses it as one
/// of a private function (the refusal), before the handler or the caller gets anything. The
/// record writes here what came of the call: a check before it can be old by then.
pub(crate) type Routed<'a> = &'a (dyn Fn(Option<&ErrorBody>) + Send + Sync);

impl RoutedInvocationId {
    pub(crate) fn value(self) -> Uuid {
        match self {
            Self::Requested(id) | Self::Generated(id) => id,
        }
    }
}

// Remove unfinished registrations when dispatch fails or its future is dropped.
struct InvocationRegistration<'a> {
    invocations: &'a Invocations,
    id: Uuid,
    generation: u64,
    caller: Option<&'a WorkerConnection>,
    request: Option<Uuid>,
    engine_generated_id: bool,
    for_observer: bool,
    index: Arc<DeliveryIndex>,
}

impl Drop for InvocationRegistration<'_> {
    fn drop(&mut self) {
        if let (Some(caller), Some(request)) = (self.caller, self.request) {
            caller
                .lock_pending_requests()
                .remove(&request, self.generation);
        }
        for worker in self.caller.into_iter().chain(self.index.executor.get()) {
            worker.forget_generation(&self.id, self.generation);
        }
        if let Some((_, pending)) = self
            .invocations
            .remove_if(&self.id, |_, p| p.generation == self.generation)
            && let Some(fx) = pending.fx
        {
            fx.close();
        }
        // The engine does not reuse IDs it generates for observer deliveries.
        // For caller-selected IDs, reserve the execution until its reply or
        // disconnect so a late reply cannot complete a replacement call.
        // Neither one keeps the depth of an observer's call.
        if let Some(executor) = self.index.executor.get() {
            if self.engine_generated_id {
                executor.abandon_execution(&self.id, self.generation);
            } else if self.for_observer {
                executor.release_depth(&self.id, self.generation);
            }
        }
    }
}

#[derive(Default)]
pub struct InvocationHandler {
    invocations: Invocations,
    generation: std::sync::atomic::AtomicU64,
    /// Consulted on every invocation (the routed observer hook). Set once by
    /// `Engine::new`; a handler without it observes nothing.
    observers: std::sync::OnceLock<Arc<ObserverRegistry>>,
    /// Notes down each call for `engine::fx::audit`. Set once by `Engine::new`.
    audit: std::sync::OnceLock<Arc<crate::engine::fx_graph::FxGraphs>>,
    #[cfg(test)]
    metrics_for_test: Option<Arc<MetricsAccumulator>>,
}
/// A call in the audit. Dropped without an answer, it counts as failed.
struct Audited<'a>(Option<(&'a Arc<crate::engine::fx_graph::FxGraphs>, u64)>);

impl Drop for Audited<'_> {
    fn drop(&mut self) {
        if let Some((graphs, key)) = self.0 {
            graphs.note_failed(key);
        }
    }
}

impl InvocationHandler {
    pub fn new() -> Self {
        Self {
            invocations: Arc::new(DashMap::new()),
            generation: Default::default(),
            observers: std::sync::OnceLock::new(),
            audit: std::sync::OnceLock::new(),
            #[cfg(test)]
            metrics_for_test: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_metrics_for_test(accumulator: Arc<MetricsAccumulator>) -> Self {
        Self {
            metrics_for_test: Some(accumulator),
            ..Self::default()
        }
    }

    fn metrics_accumulator(&self) -> &MetricsAccumulator {
        #[cfg(test)]
        if let Some(accumulator) = &self.metrics_for_test {
            return accumulator;
        }
        crate::workers::observability::metrics::get_metrics_accumulator()
    }

    /// A call sent to a worker, which answers it later.
    fn record_deferred(&self, function_id: &str, duration: f64) {
        let metrics = get_engine_metrics();
        let attributes = [
            KeyValue::new("function_id", function_id.to_string()),
            KeyValue::new("status", "deferred"),
        ];
        metrics.invocations_total.add(1, &attributes);
        metrics.invocation_duration.record(duration, &attributes);
        // The accumulator for readable metrics.
        self.metrics_accumulator()
            .record_invocation(function_id, InvocationOutcome::Deferred);
    }

    pub(crate) fn set_observers(&self, observers: Arc<ObserverRegistry>) {
        let _ = self.observers.set(observers);
    }

    pub(crate) fn set_audit(&self, graphs: Arc<crate::engine::fx_graph::FxGraphs>) {
        let _ = self.audit.set(graphs);
    }

    pub fn remove(&self, invocation_id: &Uuid) -> Option<Invocation> {
        self.take_if(invocation_id, |_| true)
    }

    /// An unsolicited reply has no observer accounting. For the original caller's
    /// live request, use the recorded observer set, not identifiers in the reply.
    pub(crate) fn observers_for_rejected_reply(
        &self,
        caller: &WorkerConnection,
        request: &Uuid,
    ) -> Option<Arc<crate::observer::ActiveSet>> {
        let requests = caller.lock_pending_requests();
        let mut live = requests
            .deliveries(request)
            .iter()
            .filter_map(|(delivery, generation)| {
                let pending = self.invocations.get(delivery)?;
                (pending.generation == *generation && pending.worker_id == Some(caller.id))
                    .then(|| pending.observer_set.clone())
            });
        let set = live.next()?;
        if live.next().is_some() { None } else { set }
    }

    /// The router checks the executor's delivery index for all replies. Verify
    /// the restricted binding too before removing a live invocation.
    /// `Err` denotes a different executor, not a late reply to an absent call.
    pub(crate) fn take_reply(
        &self,
        id: &Uuid,
        worker: Uuid,
        generation: Option<u64>,
    ) -> Result<Option<Invocation>, ()> {
        let mut allowed = true;
        let pending = self.take_if(id, |p| {
            if generation.is_some_and(|g| g != p.generation) {
                return false;
            }
            allowed = p.fx.as_ref().is_none_or(|fx| fx.owned_by(worker));
            allowed
        });
        allowed.then_some(pending).ok_or(())
    }

    /// The outbound writer claims a pending delivery that did not fit before
    /// recording its size and completing it. A reply or cancellation uses a
    /// different claim path, even if its error code matches the writer's.
    pub(crate) fn take_generation(&self, id: &Uuid, generation: Option<u64>) -> Option<Invocation> {
        let pending = self.take_if(id, |p| generation.is_none_or(|g| g == p.generation))?;
        if let Some(delivery) = &pending.observer_delivery {
            let _ = delivery.refusal.set(DeliveryRefusal::Oversize(*id));
        }
        Some(pending)
    }

    fn take_if(
        &self,
        id: &Uuid,
        predicate: impl FnOnce(&Invocation) -> bool,
    ) -> Option<Invocation> {
        let (_, pending) = self
            .invocations
            .remove_if(id, |_, pending| predicate(pending))?;
        if let Some(fx) = &pending.fx {
            fx.close();
        }
        Some(pending)
    }

    /// Whether the engine waits for the answer to `invocation_id`, a call of
    /// `function_id`.
    pub(crate) fn is_pending(&self, invocation_id: &Uuid, function_id: &str) -> bool {
        self.invocations
            .get(invocation_id)
            .is_some_and(|invocation| invocation.function_id == function_id)
    }

    /// The connection that made a running call (`None` inside: the engine),
    /// or `None` when the call is not running.
    pub(crate) fn caller_of(&self, invocation_id: &Uuid) -> Option<Option<Uuid>> {
        self.invocations
            .get(invocation_id)
            .map(|invocation| invocation.worker_id)
    }

    pub fn halt_invocation(&self, invocation_id: &Uuid) {
        self.halt_generation(invocation_id, None);
    }

    pub(crate) fn halt_generation(&self, invocation_id: &Uuid, generation: Option<u64>) {
        if let Some(invocation) = self.take_if(invocation_id, |p| {
            generation.is_none_or(|g| g == p.generation)
        }) {
            invocation.complete(Completion::from(Err(ErrorBody {
                code: "invocation_stopped".into(),
                message: "Invocation stopped".into(),
                stacktrace: None,
                details: None,
            })));
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handle_invocation(
        &self,
        invocation_id: Option<Uuid>,
        worker_id: Option<Uuid>,
        function_id: String,
        body: Value,
        function_handler: Function,
        traceparent: Option<String>,
        baggage: Option<String>,
        session: Option<Arc<Session>>,
        metadata: Option<Arc<Value>>,
    ) -> Result<Result<Option<Value>, ErrorBody>, RecvError> {
        self.handle_invocation_inner(
            invocation_id.map(RoutedInvocationId::Requested),
            worker_id,
            None,
            worker_id,
            function_id,
            crate::protocol::DEFAULT_NAMESPACE,
            Dispatch::Value {
                handler: function_handler.handler,
                body,
            },
            traceparent,
            baggage,
            session,
            metadata,
            InvocationCtx::engine_internal(),
            None,
            None,
        )
        .await
    }

    /// `namespace` is where `function_handler` was resolved; `ctx` carries
    /// the caller, observe depth and activation the call arrived with.
    /// `routed`: see [`Routed`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_invocation_with_handler(
        &self,
        invocation_id: Option<Uuid>,
        caller: Option<&WorkerConnection>,
        function_id: String,
        namespace: &str,
        body: Value,
        function_handler: Arc<HandlerFn>,
        traceparent: Option<String>,
        baggage: Option<String>,
        session: Option<Arc<Session>>,
        metadata: Option<Arc<Value>>,
        ctx: InvocationCtx,
        routed: Option<Routed<'_>>,
    ) -> Result<Result<Option<Value>, ErrorBody>, RecvError> {
        let worker_id = caller.map(|worker| worker.id);
        self.handle_invocation_inner(
            invocation_id.map(RoutedInvocationId::Requested),
            worker_id,
            caller.filter(|_| invocation_id.is_some()),
            worker_id,
            function_id,
            namespace,
            Dispatch::Value {
                handler: function_handler,
                body,
            },
            traceparent,
            baggage,
            session,
            metadata,
            ctx,
            None,
            routed,
        )
        .await
    }

    /// An observer activation: a call no connection made, of `function_id`
    /// resolved in `namespace`, running `dispatch`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_activation(
        &self,
        invocation_id: Uuid,
        function_id: String,
        namespace: &str,
        dispatch: Dispatch,
        traceparent: Option<String>,
        baggage: Option<String>,
        session: Option<Arc<Session>>,
        metadata: Option<Arc<Value>>,
        ctx: InvocationCtx,
        delivery: &mut ObserverDelivery,
        routed: Option<Routed<'_>>,
    ) -> Result<Result<Option<Value>, ErrorBody>, RecvError> {
        self.handle_invocation_inner(
            Some(RoutedInvocationId::Generated(invocation_id)),
            None,
            None,
            None,
            function_id,
            namespace,
            dispatch,
            traceparent,
            baggage,
            session,
            metadata,
            ctx,
            Some(delivery),
            routed,
        )
        .await
    }

    /// A call through an observer: `host` sent it and gets its answer, and
    /// it is the observing worker's call. `observing` is the observing
    /// connection (`None` for an observer the engine owns): a private
    /// target takes the call only from it, as RBAC takes the observing
    /// worker's `session`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handle_observer_call(
        &self,
        invocation_id: RoutedInvocationId,
        host: &WorkerConnection,
        observing: Option<Uuid>,
        function_id: String,
        namespace: &str,
        body: Value,
        function_handler: Arc<HandlerFn>,
        traceparent: Option<String>,
        baggage: Option<String>,
        session: Option<Arc<Session>>,
        metadata: Option<Arc<Value>>,
        ctx: InvocationCtx,
        delivery: &mut ObserverDelivery,
        routed: Option<Routed<'_>>,
    ) -> Result<Result<Option<Value>, ErrorBody>, RecvError> {
        self.handle_invocation_inner(
            Some(invocation_id),
            Some(host.id),
            Some(host),
            observing,
            function_id,
            namespace,
            Dispatch::Value {
                handler: function_handler,
                body,
            },
            traceparent,
            baggage,
            session,
            metadata,
            ctx,
            Some(delivery),
            routed,
        )
        .await
    }

    /// `worker_id` and `caller` are the calling connection; `routed_as` is
    /// whose call a private function checks (the calling connection, or the
    /// observing one for a call through an observer).
    #[allow(clippy::too_many_arguments)]
    async fn handle_invocation_inner(
        &self,
        invocation_id: Option<RoutedInvocationId>,
        worker_id: Option<Uuid>,
        caller: Option<&WorkerConnection>,
        routed_as: Option<Uuid>,
        function_id: String,
        namespace: &str,
        dispatch: Dispatch,
        traceparent: Option<String>,
        baggage: Option<String>,
        session: Option<Arc<Session>>,
        metadata: Option<Arc<Value>>,
        ctx: InvocationCtx,
        observer_delivery: Option<&mut ObserverDelivery>,
        routed: Option<Routed<'_>>,
    ) -> Result<Result<Option<Value>, ErrorBody>, RecvError> {
        // The routed observer hook (protocol.md §3.2). Unobserved — the usual
        // case — it costs one atomic load and copies nothing; observed, it
        // keeps only what the active observers need. A private function is
        // invoked by its host only.
        let observers = self.observers.get();
        let route = observers.map(|registry| {
            registry
                .route(namespace, &function_id, routed_as)
                .map(|set| (registry, set))
        });
        if let Some(routed) = routed {
            routed(route.as_ref().and_then(|route| route.as_ref().err()));
        }
        let observed = match route {
            Some(Err(refused)) => return Ok(Err(refused)),
            Some(Ok((registry, Some(set)))) => {
                // An encoded input is decoded only for observers that keep it.
                let decoded;
                let body = match &dispatch {
                    Dispatch::Value { body, .. } => body,
                    Dispatch::Encoded { body, .. } if set.needs.input => {
                        decoded = body.to_value();
                        &decoded
                    }
                    Dispatch::Encoded { .. } => &Value::Null,
                };
                let handler = match &dispatch {
                    Dispatch::Value { handler, .. } => handler,
                    Dispatch::Encoded { registration, .. } => registration,
                };
                Some(registry.begin_routed(set, body, &metadata, &traceparent, &baggage, handler))
            }
            Some(Ok((_, None))) | None => None,
        };
        // The context goes in scope around the handler (and is kept for the
        // hook) unless there is nothing in it: engine orchestration at depth 0,
        // with no context around it already, is the same as none.
        let ctx: Option<Arc<InvocationCtx>> =
            (observed.is_some() || !ctx.is_blank() || InvocationCtx::current().is_some())
                .then(|| Arc::new(ctx));

        // Create span with dynamic name using the function_id
        // Using OTEL semantic conventions for FaaS (Function as a Service)
        let is_builtin = crate::workers::telemetry::is_iii_builtin_function_id(&function_id);

        // Decide whether the ENGINE emits its own `call <fn>` span here
        // (policy in `telemetry::should_suppress_invocation_span`):
        //   - Observability functions (`engine::traces::*`, `engine::logs::*`,
        //     …) are NEVER traced — the pipeline must not observe itself.
        //   - Built-in functions (`state::*`, `stream::*`, `engine::*`,
        //     `configuration::*`, `iii::*`, …) execute in-process, so this
        //     span is the only possible record of the call. Emitted when the
        //     caller supplied a `traceparent` — the call then nests inside
        //     the caller's trace (and carries error status when it fails).
        //     Context-free built-in calls (console RPC polling, boot reads,
        //     engine machinery) stay suppressed so they never root new
        //     single-span traces; `III_OTEL_TRACE_BUILTINS=true` forces them.
        //   - Worker-routed (non-builtin) functions are executed by an external
        //     worker that emits its own handler span (`execute <fn>`, INTERNAL,
        //     service = that worker). An engine-side `call` span would wrap the
        //     same logical invocation as a cross-service duplicate, so suppress
        //     it and let the worker's span be the canonical one.
        // A built-in that is asked for no handler, such as what a console polls, touches nothing
        // that somebody would look for.
        let mut audited = self
            .audit
            .get()
            .filter(|_| !is_builtin || traceparent.is_some())
            .map(|graphs| {
                let call = crate::engine::Noted {
                    caller: routed_as.or(worker_id),
                    said: ctx.as_ref().and_then(|ctx| ctx.caller()),
                    namespace,
                    function_id: &function_id,
                    baggage: baggage.as_deref(),
                };
                Audited(Some((graphs, graphs.note_call(&call, None))))
            });
        let suppress_span = crate::workers::telemetry::should_suppress_invocation_span(
            &function_id,
            traceparent.is_some(),
            crate::workers::telemetry::trace_builtins_enabled(),
        );

        let span = if suppress_span {
            tracing::Span::none()
        } else {
            tracing::info_span!(
                "call",
                otel.name = %format!("call {}", function_id),
                otel.kind = "server",
                otel.status_code = tracing::field::Empty,
                // FAAS semantic conventions (https://opentelemetry.io/docs/specs/semconv/faas/)
                "faas.invoked_name" = %function_id,
                "faas.trigger" = "other",  // III Engine uses its own invocation mechanism
                // Keep function_id for backward compatibility
                function_id = %function_id,
                // Tag internal vs user functions for filtering
                "iii.function.kind" = if is_builtin { "internal" } else { "user" },
                // Set below when the call sits in a chain of observers: an
                // `observability::on-span` event takes it (loop guard).
                "iii.observe_depth" = tracing::field::Empty,
            )
            .with_parent_headers(traceparent.as_deref(), None, baggage.as_deref())
        };
        let depth = ctx.as_ref().map_or(0, |ctx| ctx.observe_depth);
        if depth > 0 {
            span.record(
                crate::workers::observability::otel::OBSERVE_DEPTH_ATTRIBUTE,
                depth,
            );
        }

        // Run the dispatch under the caller's OTel context whenever one was
        // provided, for BOTH worker-routed and built-in calls:
        //   - Worker-routed: the engine span is suppressed, so there is no
        //     tracing span left to carry the caller's context across the WS
        //     boundary. Attaching it lets the worker's own span (and its
        //     descendants) nest under the caller's trace instead of orphaning
        //     into a new one. `WorkerConnection::handle_function` falls back to
        //     this ambient context (see `worker_connections/traits.rs`).
        //   - Built-in: a stream write calls `stream::on-changed`, whose
        //     activations take the writer's trace context. Without the caller
        //     context they would root a brand-new, disconnected trace;
        //     attaching it nests them under the writer.
        let dispatch_cx = if traceparent.is_some() || baggage.is_some() {
            let cx = crate::telemetry::extract_context(traceparent.as_deref(), baggage.as_deref());
            // The caller's baggage names the CALLER; rewrite `iii.function.id`
            // to the function being invoked so worker-side spans are attributed
            // to their owning function (mirrors the enqueue boundary in
            // `engine/mod.rs` and the `fn_queue` consumer in `queue.rs`).
            // Built-ins execute in-process under the caller's identity and are
            // left untouched.
            Some(if is_builtin {
                cx
            } else {
                crate::telemetry::with_function_id_baggage(&cx, &function_id)
            })
        } else {
            None
        };

        let invocation_fut = async {
            let fx = ctx.as_ref().and_then(|ctx| ctx.fx_delivery()).cloned();
            // The caller's request id remains on its response. A restricted executor gets
            // a fresh delivery id, so even a late result from the same connection cannot
            // end a replacement execution which reuses a caller-selected request id.
            let request = match invocation_id {
                Some(RoutedInvocationId::Requested(id)) if caller.is_some_and(|c| c.features.observe_v2()) => Some(id),
                _ => None,
            };
            let engine_generated_id = matches!(invocation_id, Some(RoutedInvocationId::Generated(_)));
            let invocation_id = invocation_id.filter(|_| fx.is_none()).map(RoutedInvocationId::value).unwrap_or_else(Uuid::new_v4);
            let generation = self.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (sender, receiver) = oneshot::channel::<Completion>();
            // What an `observe.v2` host's answer says it delivered.
            let mut delivered = None;
            // A worker can reply or disconnect before its handler returns Deferred.
            let dashmap::mapref::entry::Entry::Vacant(slot) = self.invocations.entry(invocation_id) else {
                return Ok(Err(ErrorBody::new("invocation_id_in_use", "Invocation ID is already in use")));
            };
            let index = Arc::new(DeliveryIndex {
                invocation_id,
                generation,
                ..DeliveryIndex::default()
            });
            slot.insert(Invocation {
                generation,
                fx,
                observer_set: observed.as_ref().and_then(|call| call.active_set()),
                observer_delivery: observer_delivery.is_some().then(|| index.clone()),
                id: invocation_id,
                function_id: function_id.clone(),
                worker_id,
                reply: ReplyTo::Waiting(sender),
                traceparent,
                baggage,
            });
            let _registration = InvocationRegistration {
                caller,
                request,
                engine_generated_id,
                for_observer: observer_delivery.is_some(),
                index: index.clone(),
                invocations: &self.invocations,
                id: invocation_id,
                generation,
            };

            if let Some(caller) = caller {
                let mut invocations = caller.invocations.lock();
                // Cleanup sets this flag before taking the same lock to drain IDs.
                if caller.cleanup_claimed.load(std::sync::atomic::Ordering::SeqCst) {
                    return Ok(Err(ErrorBody {
                        code: "invocation_stopped".into(),
                        message: "Invocation stopped".into(),
                        stacktrace: None,
                        details: None,
                    }));
                }
                invocations.insert(invocation_id, Some(generation));
                if let Some(request) = request {
                    caller.lock_pending_requests().insert(request, invocation_id, generation);
                }
            }

            // Start timer for invocation duration
            let start_time = std::time::Instant::now();
            let metrics = get_engine_metrics();

            // In scope while the handler runs, so a worker-hosted function's
            // `InvokeFunction` frame carries this call's caller, depth and
            // activation (`WorkerConnection::handle_function`).
            // `Either`, not an `async` block: a block adds a state machine to
            // every call (about 80 ns in `concurrent_invocation_bench`).
            let handler = match dispatch {
                Dispatch::Value { handler, body } => {
                    futures::future::Either::Left(call_handler_with_metadata(
                        handler,
                        Some(invocation_id),
                        body,
                        session,
                        metadata,
                    ))
                }
                Dispatch::Encoded { handler, body, .. } => futures::future::Either::Right((handler.run)(
                    Some(invocation_id),
                    body,
                    session,
                    metadata,
                )),
            };
            let result = DELIVERY_INDEX.scope(index.clone(), async {
                match &ctx {
                    Some(ctx) => InvocationCtx::scope(ctx.clone(), handler).await,
                    None => handler.await,
                }
            }).await;

            // Calculate duration
            let duration = start_time.elapsed().as_secs_f64();

            let result = match result {
                FunctionResult::Success(result) => {
                    tracing::debug!(invocation_id = %invocation_id, function_id = %function_id, "Function completed successfully");
                    tracing::Span::current().record("otel.status_code", "OK");

                    // Record metrics
                    let attributes = [
                        KeyValue::new("function_id", function_id.clone()),
                        KeyValue::new("status", "ok"),
                    ];
                    metrics.invocations_total.add(1, &attributes);
                    metrics.invocation_duration.record(duration, &attributes);

                    // Update accumulator for readable metrics
                    let acc = self.metrics_accumulator();
                    acc.record_invocation(&function_id, InvocationOutcome::Success);
                    // Copied once, by the first successful user call.
                    if acc.first_user_success_fn.get().is_none()
                        && !crate::workers::telemetry::is_iii_builtin_function_id(&function_id)
                    {
                        let _ = acc.first_user_success_fn.set(function_id.clone());
                    }

                    Ok(Ok(result))
                }
                FunctionResult::Failure(error) => {
                    tracing::debug!(invocation_id = %invocation_id, function_id = %function_id, error_code = %error.code, "Function failed: {}", error.message);
                    let current_span = tracing::Span::current();
                    current_span.record("otel.status_code", "ERROR");
                    // Attach the error onto the span so the trace UI can render
                    // detail — a bare ERROR status carries no message. The
                    // console's error tab reads `error.message`/`error.type`
                    // attributes and an `exception` event. No-op when the engine
                    // span is suppressed for a worker-routed call (that worker's
                    // own span carries the failure instead).
                    current_span.set_attribute("error.message", error.message.clone());
                    current_span.set_attribute("error.type", error.code.clone());
                    let mut exception_attrs = vec![
                        KeyValue::new("exception.message", error.message.clone()),
                        KeyValue::new("exception.type", error.code.clone()),
                    ];
                    if let Some(stacktrace) = error.stacktrace.clone() {
                        current_span.set_attribute("error.stack", stacktrace.clone());
                        exception_attrs.push(KeyValue::new("exception.stacktrace", stacktrace));
                    }
                    current_span.add_event("exception", exception_attrs);

                    // Record metrics
                    let mut attributes = [
                        KeyValue::new("function_id", function_id.clone()),
                        KeyValue::new("status", "error"),
                    ];
                    metrics.invocations_total.add(1, &attributes);
                    metrics.invocation_duration.record(duration, &attributes);
                    attributes[1] = KeyValue::new("error_code", error.code.clone());
                    metrics.invocation_errors_total.add(1, &attributes);

                    // Update accumulator for readable metrics
                    let acc = self.metrics_accumulator();
                    acc.record_invocation(&function_id, InvocationOutcome::Error);
                    if !crate::workers::telemetry::is_iii_builtin_function_id(&function_id) {
                        let _ = acc.first_user_failure_fn.set(function_id.clone());
                    }

                    Ok(Err(error))
                }
                FunctionResult::NoResult => {
                    tracing::debug!(invocation_id = %invocation_id, function_id = %function_id, "Function no result");
                    tracing::Span::current().record("otel.status_code", "OK");

                    // Record metrics
                    let attributes = [
                        KeyValue::new("function_id", function_id.clone()),
                        KeyValue::new("status", "ok"),
                    ];
                    metrics.invocations_total.add(1, &attributes);
                    metrics.invocation_duration.record(duration, &attributes);

                    // Update accumulator for readable metrics
                    let acc = self.metrics_accumulator();
                    acc.record_invocation(&function_id, InvocationOutcome::Success);

                    Ok(Ok(None))
                }
                FunctionResult::Deferred => {
                    tracing::debug!(invocation_id = %invocation_id, function_id = %function_id, "Function deferred");

                    // Drop metric attributes before waiting for the worker response.
                    self.record_deferred(&function_id, duration);

                    receiver.await.map(|completion| {
                        delivered = completion.delivered;
                        completion.result
                    })
                }
            };
            if let Some(delivery) = observer_delivery {
                delivery.refusal = index.refusal.get().copied();
            }
            match &result {
                Ok(Ok(_)) => {
                    if let Some(audited) = &mut audited {
                        audited.0 = None;
                    }
                    tracing::Span::current().record("otel.status_code", "OK");
                }
                Ok(Err(_)) | Err(_) => {
                    tracing::Span::current().record("otel.status_code", "ERROR");
                }
            };
            if let Some(registry) = observers {
                match observed {
                    // An observed call always keeps its context.
                    Some(mut observed) => {
                        if let Some(executor) = index.executor.get() {
                            observed.confirm_executor(executor.id);
                        }
                        if let Some(ctx) = &ctx {
                            registry.complete(
                                observed,
                                namespace,
                                &function_id,
                                invocation_id,
                                &result,
                                delivered,
                                ctx,
                            );
                        }
                    }
                    // Unobserved when it began: the observers its host's
                    // match hook named are counted, not activated.
                    None => {
                        if let Some(delivered) = delivered {
                            registry.not_held(
                                namespace,
                                &function_id,
                                delivered.delivery.named(),
                            );
                        }
                    }
                }
            }
            result
        }
        .instrument(span);

        match dispatch_cx {
            // Engine span suppressed for a worker-routed call: run the dispatch
            // under the caller's OTel context so the worker's span nests under
            // the caller's trace instead of orphaning into a new one.
            Some(cx) => {
                use opentelemetry::trace::FutureExt as _;
                invocation_fut.with_context(cx).await
            }
            None => invocation_fut.await,
        }
    }
}

#[cfg(test)]
mod snapshot_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejected_reply_accounting_uses_the_unique_pending_request_on_its_connection() {
        use crate::observer::events::test_support;
        use tokio::sync::mpsc;

        let engine = Arc::new(crate::engine::Engine::new());
        let _source = test_support::capture(&engine, "test::source");
        let _sink = test_support::capture(&engine, "test::sink");
        let _observer =
            test_support::observe(&engine, "test", "test::source", "test::sink", None).await;
        let set = engine
            .observers
            .watch(crate::protocol::DEFAULT_NAMESPACE, "test::source")
            .unwrap();
        let handler = InvocationHandler::new();
        let (tx, _rx) = mpsc::channel(8);
        let caller = WorkerConnection::new(tx.clone());
        let other = WorkerConnection::new(tx);
        let request = Uuid::new_v4();
        let register = |worker, generation, observer_set| {
            let delivery = Uuid::new_v4();
            let (sender, _receiver) = oneshot::channel();
            handler.invocations.insert(
                delivery,
                Invocation {
                    generation,
                    fx: None,
                    observer_set,
                    observer_delivery: None,
                    id: delivery,
                    function_id: "test::source".into(),
                    worker_id: Some(worker),
                    reply: ReplyTo::Waiting(sender),
                    traceparent: None,
                    baggage: None,
                },
            );
            delivery
        };
        let first = register(caller.id, 0, Some(set.clone()));
        caller.lock_pending_requests().insert(request, first, 0);
        let first_registration = InvocationRegistration {
            invocations: &handler.invocations,
            id: first,
            generation: 0,
            caller: Some(&caller),
            request: Some(request),
            engine_generated_id: false,
            for_observer: false,
            index: Arc::default(),
        };
        let unrelated = register(other.id, 1, None);
        other.lock_pending_requests().insert(request, unrelated, 1);
        assert!(
            handler
                .observers_for_rejected_reply(&other, &request)
                .is_none()
        );
        assert!(
            handler
                .observers_for_rejected_reply(&caller, &first)
                .is_none()
        );
        assert!(Arc::ptr_eq(
            &set,
            &handler
                .observers_for_rejected_reply(&caller, &request)
                .unwrap()
        ));

        let second = register(caller.id, 2, Some(set.clone()));
        caller.lock_pending_requests().insert(request, second, 2);
        let second_registration = InvocationRegistration {
            invocations: &handler.invocations,
            id: second,
            generation: 2,
            caller: Some(&caller),
            request: Some(request),
            engine_generated_id: false,
            for_observer: false,
            index: Arc::default(),
        };
        assert!(
            handler
                .observers_for_rejected_reply(&caller, &request)
                .is_none()
        );
        drop(first_registration);
        assert_eq!(
            caller.lock_pending_requests().deliveries(&request),
            &[(second, 2)]
        );
        assert!(
            handler
                .observers_for_rejected_reply(&caller, &request)
                .is_some()
        );
        drop(second_registration);
        assert!(
            caller
                .lock_pending_requests()
                .deliveries(&request)
                .is_empty()
        );
        assert!(
            handler
                .observers_for_rejected_reply(&caller, &request)
                .is_none()
        );
    }

    /// The engine's span of a call made inside a chain of observers records
    /// the depth (`iii.observe_depth`), and the stored span carries it: what
    /// `observability::on-span` takes for its loop guard.
    #[tokio::test]
    async fn an_invocation_span_records_its_observe_depth() {
        use opentelemetry::trace::TracerProvider as _;
        use tracing_subscriber::prelude::*;

        crate::workers::observability::metrics::ensure_default_meter();
        let storage = Arc::new(crate::workers::observability::otel::InMemorySpanStorage::new(100));
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_simple_exporter(
                crate::workers::observability::otel::InMemorySpanExporter::with_storage(
                    storage.clone(),
                    "engine".to_string(),
                ),
            )
            .build();
        let subscriber = tracing_subscriber::registry().with(
            tracing_opentelemetry::OpenTelemetryLayer::new(provider.tracer("test")),
        );
        let _default = tracing::subscriber::set_default(subscriber);

        let handler = InvocationHandler::new();
        let function: Arc<HandlerFn> =
            Arc::new(|_, data, _, _| Box::pin(async move { FunctionResult::Success(Some(data)) }));
        // A built-in call is traced when it carries the caller's context.
        let traceparent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        for (function_id, depth) in [("iii::depth-probe", 2), ("iii::flat-probe", 0)] {
            let result = handler
                .handle_invocation_with_handler(
                    Some(Uuid::new_v4()),
                    None,
                    function_id.to_string(),
                    "default",
                    serde_json::json!({}),
                    function.clone(),
                    Some(traceparent.to_string()),
                    None,
                    None,
                    None,
                    InvocationCtx::engine_internal_at(depth),
                    None,
                )
                .await;
            assert!(matches!(result, Ok(Ok(_))));
        }
        let depth_of = |name: &str| {
            storage
                .get_spans()
                .into_iter()
                .find(|span| span.name == name)
                .map(|span| span.observe_depth)
        };
        assert_eq!(depth_of("call iii::depth-probe"), Some(2));
        assert_eq!(depth_of("call iii::flat-probe"), Some(0));
    }

    #[test]
    fn test_invocation_handler_new() {
        let handler = InvocationHandler::new();
        assert!(handler.invocations.is_empty());
    }

    #[test]
    fn test_invocation_handler_default() {
        let handler = InvocationHandler::default();
        assert!(handler.invocations.is_empty());
    }

    #[test]
    fn test_invocation_handler_remove_nonexistent() {
        let handler = InvocationHandler::new();
        let id = Uuid::new_v4();
        let result = handler.remove(&id);
        assert!(result.is_none());
    }

    #[test]
    fn test_invocation_handler_remove_existing() {
        let handler = InvocationHandler::new();
        let id = Uuid::new_v4();
        let (sender, _receiver) = oneshot::channel();

        let invocation = Invocation {
            generation: 0,
            fx: None,
            observer_set: None,
            observer_delivery: None,
            id,
            function_id: "test_fn".to_string(),
            worker_id: None,
            reply: ReplyTo::Waiting(sender),
            traceparent: None,
            baggage: None,
        };
        handler.invocations.insert(id, invocation);

        let removed = handler.remove(&id);
        assert!(removed.is_some());
        assert_eq!(removed.unwrap().id, id);
        assert!(handler.invocations.is_empty());
    }

    #[test]
    fn test_invocation_handler_halt_invocation_sends_error() {
        let handler = InvocationHandler::new();
        let id = Uuid::new_v4();
        let (sender, mut receiver) = oneshot::channel();

        let invocation = Invocation {
            generation: 0,
            fx: None,
            observer_set: None,
            observer_delivery: None,
            id,
            function_id: "test_fn".to_string(),
            worker_id: None,
            reply: ReplyTo::Waiting(sender),
            traceparent: None,
            baggage: None,
        };
        handler.invocations.insert(id, invocation);

        handler.halt_invocation(&id);

        // The invocation should have been removed.
        assert!(handler.invocations.is_empty());

        // The receiver should get an error result, which nobody delivered.
        let result = receiver.try_recv();
        assert!(result.is_ok());
        let completion = result.unwrap();
        assert!(completion.delivered.is_none());
        let error = completion.result.unwrap_err();
        assert_eq!(error.code, "invocation_stopped");
        assert_eq!(error.message, "Invocation stopped");
    }

    #[test]
    fn a_call_is_pending_until_its_answer_is_taken() {
        let handler = InvocationHandler::new();
        let id = Uuid::new_v4();
        let (sender, _receiver) = oneshot::channel();
        handler.invocations.insert(
            id,
            Invocation {
                generation: 0,
                fx: None,
                observer_set: None,
                observer_delivery: None,
                id,
                function_id: "orders::create".to_string(),
                worker_id: None,
                reply: ReplyTo::Waiting(sender),
                traceparent: None,
                baggage: None,
            },
        );
        assert!(handler.is_pending(&id, "orders::create"));
        assert!(
            !handler.is_pending(&id, "orders::other"),
            "another function"
        );
        assert!(!handler.is_pending(&Uuid::new_v4(), "orders::create"));
        handler.remove(&id);
        assert!(!handler.is_pending(&id, "orders::create"));
    }

    #[test]
    fn test_invocation_handler_halt_nonexistent_is_noop() {
        let handler = InvocationHandler::new();
        let id = Uuid::new_v4();
        // Should not panic.
        handler.halt_invocation(&id);
    }

    #[test]
    fn dispatch_baggage_rewrite_names_the_target_function() {
        // `handle_invocation` rewrites `iii.function.id` in the dispatch
        // context for non-builtin targets (extract → rewrite → inject is the
        // exact path the worker-bound baggage header takes), so worker-side
        // spans are attributed to the function they serve — not the caller.
        let caller = "iii.session.id=s-1,iii.function.id=parent::fn";
        let cx = crate::telemetry::extract_context(None, Some(caller));
        let rewritten = crate::telemetry::with_function_id_baggage(&cx, "child::fn");
        let header =
            crate::telemetry::inject_baggage_from_context(&rewritten).expect("baggage header");
        assert!(header.contains("iii.function.id=child::fn"));
        assert!(!header.contains("iii.function.id=parent::fn"));
        assert!(
            header.contains("iii.session.id=s-1"),
            "other entries preserved"
        );
    }

    #[test]
    fn test_invocation_handler_multiple_invocations() {
        let handler = InvocationHandler::new();
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let (sender1, _rx1) = oneshot::channel();
        let (sender2, _rx2) = oneshot::channel();

        handler.invocations.insert(
            id1,
            Invocation {
                generation: 0,
                fx: None,
                observer_set: None,
                observer_delivery: None,
                id: id1,
                function_id: "fn1".to_string(),
                worker_id: None,
                reply: ReplyTo::Waiting(sender1),
                traceparent: None,
                baggage: None,
            },
        );
        handler.invocations.insert(
            id2,
            Invocation {
                generation: 0,
                fx: None,
                observer_set: None,
                observer_delivery: None,
                id: id2,
                function_id: "fn2".to_string(),
                worker_id: Some(Uuid::new_v4()),
                reply: ReplyTo::Waiting(sender2),
                traceparent: Some("00-trace-id".to_string()),
                baggage: Some("key=value".to_string()),
            },
        );

        assert_eq!(handler.invocations.len(), 2);

        let removed = handler.remove(&id1);
        assert!(removed.is_some());
        assert_eq!(handler.invocations.len(), 1);

        let removed = handler.remove(&id2);
        assert!(removed.is_some());
        assert!(handler.invocations.is_empty());
    }
}
