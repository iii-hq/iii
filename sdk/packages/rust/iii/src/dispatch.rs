//! Running handlers and delivering their calls.
//!
//! Both paths go through [`execute`]: the remote one (an `invokefunction`
//! from the engine) and the local one (a [`call`](crate::IIIClient::call) of
//! a function this worker hosts, once the engine confirmed it). So both
//! create the same `execute <fn>` span, set the same current invocation and
//! produce the same error shape.
//!
//! Then the call is delivered. Filters are iii's, and run where the call's
//! parts are: the engine evaluates the capture and filters of every call it
//! routes (it holds the input, the answer, the caller and the metadata), and
//! this host those of the calls it makes to its own functions, which the
//! engine never sees. The host runs what is worker code for both: the
//! function's match hook, which reads the observers' args, and its deliver
//! hook.
//!
//! - A local call: iii's delivery evaluates the capture and compiled filters of
//!   the function's observers and reports the matches in the batched
//!   `invocationsobserved` frames. Without a match hook, the compiled set's
//!   [`Plan`] for the call's outcome matches them: through an index of their
//!   equality conditions ([`FilterIndex`](iii_filter::FilterIndex)), or by a
//!   scan of every filter for a set of at most
//!   [`SCAN_MAX`](crate::observable::SCAN_MAX) observers, or one most of
//!   whose observers the index would evaluate anyway. The observers a match
//!   hook matched are each evaluated. Or the deliver hook delivers the call
//!   itself.
//! - A routed call: the answer says how it is delivered. Without hooks it
//!   carries nothing more, and the engine evaluates every active observer;
//!   with a match hook it lists the observers the hook matched
//!   (`invocationresult.matched`, before capture and filters; `[]` also when
//!   the host holds no observer for it to match); with a deliver hook it is
//!   the hook's answer, with `delivered: true`.
//!
//! A call with no observer and no deliver hook costs one atomic load and puts
//! nothing on the wire.
use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::FutureExt;
use iii_filter::{Doc, Roots};
use iii_helpers::observability::opentelemetry::Context as OtelContext;
use serde_json::{Value, json, value::to_raw_value};

use crate::{
    context::{Frame, InvocationCtx, in_frame, local_depth, scope_frame, with_current},
    error::Error,
    hooks::{Call, ErasedDeliverHook, same_json},
    iii::{
        DEFAULT_TIMEOUT_MS, IIIClient, PreparedEnvelope, inject_trace_headers, now_ms, parent_of,
    },
    observable::{
        ById, CompiledSet, DocParts, FunctionEntry, Observer, OutcomeIndex, Plan, panic_message,
    },
    observe::ObservedError,
    payload::{Payload, PayloadHandler},
    protocol::{
        CallAction, CallRequest, Caller, DroppedReportStats, ErrorBody, InvocationStatus,
        LocalFunctionStats, Message, observe_codes,
    },
    reporter::{CaptureMask, Gate, PendingItem, STATS_INTERVAL},
    streams::{Pumps, StreamGuard},
    types::TracePayloads,
};

/// What running a handler produced.
pub(crate) struct Executed {
    pub pumps: Pumps,
    pub result: Result<Payload, Error>,
    /// The `execute <fn>` span's context, for the reply's trace headers.
    pub otel_cx: OtelContext,
    /// The invocation the handler ran as, its trace context filled in.
    pub frame: Arc<Frame>,
}

/// Local calls nested deeper than this go through the engine instead.
pub(crate) const MAX_LOCAL_DEPTH: u32 = 64;

/// Every this many nested local calls, the next one continues on a task of
/// its own: a task is polled from the scheduler, not from inside its caller's
/// poll, so a deep chain of local calls never grows one stack by more than
/// this many levels (each costs tens of KiB of stack).
const LOCAL_LEVELS_PER_TASK: u32 = 8;

/// Reports wait this long for their function's `functionregistered` on a new
/// connection before they are dropped as `INACTIVE`.
const PARK_TIMEOUT: Duration = Duration::from_secs(30);

fn trace_payloads_enabled() -> bool {
    !std::env::var("III_DISABLE_TRACE_PAYLOADS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Whether a call's payloads are recorded: only on a recording span, only
/// while the process records payloads at all, and then as the function's
/// `rule` says for its input (`true` without one). The rule runs only when
/// the first two hold; a rule that panics counts as `false`.
fn records_payloads(
    span_recording: bool,
    process_enabled: bool,
    rule: Option<&TracePayloads>,
    input: &Value,
) -> bool {
    span_recording
        && process_enabled
        && match rule {
            None => true,
            Some(TracePayloads::Never) => false,
            Some(TracePayloads::When(record)) => {
                std::panic::catch_unwind(AssertUnwindSafe(|| record(input))).unwrap_or(false)
            }
        }
}

/// Runs `handler` inside an `execute <fn>` span (a child of `parent_cx`) with
/// `ctx` as the current invocation, `local_depth` local calls deep. A panic
/// in the handler becomes an error. The streams in an `answered` result get
/// their pipes before the handler's own streams are settled. The call's
/// input and output are recorded on the span unless the process or the
/// function's `trace_payloads_rule` says no, and a failed call's error text
/// unless `trace_error_details` is `false`: then only its type is.
///
/// An input that is text stays text, and is answered with text, unless it may
/// be recorded or may hold a stream: then it becomes a tree here.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute(
    client: &IIIClient,
    parent_cx: OtelContext,
    payload: Payload,
    metadata: Option<Value>,
    handler: PayloadHandler,
    mut ctx: InvocationCtx,
    fx: Option<crate::context::FxBinding>,
    local_depth: u32,
    answered: bool,
    trace_payloads_rule: Option<&TracePayloads>,
    trace_error_details: bool,
) -> Executed {
    use iii_helpers::observability::opentelemetry::KeyValue;
    use iii_helpers::observability::opentelemetry::trace::{
        FutureExt as OtelFutureExt, SpanKind, Status, TraceContextExt, Tracer,
    };
    use iii_helpers::observability::redact_and_truncate;

    // INTERNAL and named `execute` (not `call`): the engine already emits the
    // SERVER `call <fn>` span for a routed hop. Reusing that name would
    // duplicate an engine span under the worker's service. `execute` is
    // unique, so the worker handler span reads as a clean internal child of
    // its caller.
    let otel_cx = {
        let tracer = iii_helpers::observability::opentelemetry::global::tracer("iii-rust-sdk");
        let span = tracer
            .span_builder(format!("execute {}", ctx.function_id))
            .with_kind(SpanKind::Internal)
            .start_with_context(&tracer, &parent_cx);
        parent_cx.with_span(span)
    };
    // What the reports of this invocation carry, so their activations join
    // its trace (also from tasks the handler spawns with `scope`).
    (ctx.traceparent, ctx.baggage) = {
        let _guard = otel_cx.clone().attach();
        inject_trace_headers()
    };
    let recording = otel_cx.span().is_recording();
    let process_enabled = recording && trace_payloads_enabled();
    let may_record = process_enabled && !matches!(trace_payloads_rule, Some(TracePayloads::Never));
    let (mut payload, unread) = if may_record || payload.may_hold_stream() {
        match payload.into_value() {
            Ok(data) => (Payload::Tree(data), None),
            Err(error) => (Payload::Tree(Value::Null), Some(error)),
        }
    } else {
        (payload, None)
    };
    let streams = Arc::new(StreamGuard::new(ctx.activation.is_some()));
    if let Payload::Tree(data) = &mut payload {
        // An observer activation of an engine-built `Observed`: its captured
        // streams reach the handler as `StreamInfo`.
        let observed = ctx
            .activation
            .as_ref()
            .is_some_and(|activation| crate::streams::rewrite_observed(data, activation));
        // Every stream ref the handler receives is its own, typed or not: the
        // guard applies to it. An `Observed` envelope copies another call's.
        if !observed {
            streams.track_input(client, data);
        }
    }
    let frame = Arc::new(Frame {
        ctx: Some(ctx),
        fx,
        local_depth,
        client: Some(client.clone()),
        streams: Some(streams.clone()),
    });

    // The rule runs inside the scope and the span, as the handler: a call
    // that it makes keeps the limits of this invocation.
    let trace_payloads = match &payload {
        Payload::Tree(data) if unread.is_none() => {
            let _span = otel_cx.clone().attach();
            in_frame(frame.clone(), || {
                records_payloads(recording, process_enabled, trace_payloads_rule, data)
            })
        }
        _ => false,
    };
    let payload_max_bytes = if trace_payloads {
        iii_helpers::observability::resolve_max_bytes_from_env()
    } else {
        None
    };

    if trace_payloads {
        let (input_json, truncated) = redact_and_truncate(&payload.to_value(), payload_max_bytes);
        otel_cx.span().add_event(
            "iii.invocation.input",
            vec![
                KeyValue::new("iii.payload.json", input_json),
                KeyValue::new("iii.payload.truncated", truncated),
            ],
        );
    }

    // The handler is called inside the scope and the span: a sync handler's
    // body runs at that call.
    let run = scope_frame(frame.clone(), async move {
        match unread {
            None => handler(payload, metadata).await,
            Some(error) => Err(error),
        }
    });
    let mut result = AssertUnwindSafe(run.with_context(otel_cx.clone()))
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| {
            Err(Error::Handler(format!(
                "handler panicked: {}",
                panic_message(&panic)
            )))
        });
    if crate::streams::in_use() && result.as_ref().is_ok_and(Payload::may_hold_stream) {
        result = result.and_then(Payload::into_value).map(Payload::Tree);
    }
    let mut result_pumps = Pumps::default();
    // The streams in the result are sent: they get their pipes (and pumps)
    // first, so the guard leaves them alone. Nobody reads a void call's.
    if let Ok(Payload::Tree(value)) = &mut result {
        if answered {
            match scope_frame(frame.clone(), crate::streams::prepare(client, value)).await {
                Ok(pumps) => result_pumps = pumps,
                Err(error) => result = Err(error),
            }
        } else {
            crate::streams::release(value);
        }
    }
    if let Ok(Payload::Tree(value)) = &result {
        crate::streams::mark_transferred(value);
    }
    // R2, R3: the streams the handler received are closed, aborted or
    // cancelled now, without delaying the answer.
    streams.settle(&result);

    if trace_payloads {
        let (output_json, truncated, ok) = match &result {
            Ok(output) => {
                let (j, t) = redact_and_truncate(&output.to_value(), payload_max_bytes);
                (j, t, true)
            }
            Err(err) => {
                let error = if trace_error_details {
                    err.to_string()
                } else {
                    String::new()
                };
                let payload = json!({ "error": error });
                let (j, t) = redact_and_truncate(&payload, payload_max_bytes);
                (j, t, false)
            }
        };
        otel_cx.span().add_event(
            "iii.invocation.output",
            vec![
                KeyValue::new("iii.payload.json", output_json),
                KeyValue::new("iii.payload.truncated", truncated),
                KeyValue::new("iii.payload.ok", ok),
            ],
        );
    }

    // Record span status based on result
    {
        let span = otel_cx.span();
        match &result {
            Ok(_) => span.set_status(Status::Ok),
            Err(err) => {
                let (exc_type, exc_message, trace) = match err {
                    Error::Remote {
                        code,
                        message,
                        stacktrace,
                        ..
                    } => (
                        code.clone(),
                        message.clone(),
                        stacktrace.clone().unwrap_or_else(|| {
                            std::backtrace::Backtrace::force_capture().to_string()
                        }),
                    ),
                    other => (
                        "InvocationError".to_string(),
                        other.to_string(),
                        std::backtrace::Backtrace::force_capture().to_string(),
                    ),
                };
                if trace_error_details {
                    span.set_status(Status::error(exc_message.clone()));
                    span.add_event(
                        "exception",
                        vec![
                            KeyValue::new("exception.type", exc_type),
                            KeyValue::new("exception.message", exc_message),
                            KeyValue::new("exception.stacktrace", trace),
                        ],
                    );
                } else {
                    // With no message to tell a stream error or a timeout by,
                    // the type is its code, as a `Remote`'s is.
                    let code = err.code().filter(|code| !code.is_empty());
                    let exc_type = code.unwrap_or("InvocationError").to_string();
                    span.set_status(Status::error(""));
                    span.add_event("exception", vec![KeyValue::new("exception.type", exc_type)]);
                }
            }
        }
    }

    Executed {
        pumps: result_pumps,
        result,
        otel_cx,
        frame,
    }
}

/// The wire error of a failed handler: a `Remote` error keeps its code;
/// anything else is `invocation_failed`.
pub(crate) fn error_body(error: Error) -> ErrorBody {
    match error {
        Error::Remote {
            code,
            message,
            stacktrace,
            details,
        } => ErrorBody {
            code,
            message,
            // `Remote` is a structured, expected error owned by the handler:
            // respect `stacktrace: None` instead of backfilling the dispatch
            // loop's backtrace, which points at the SDK, not the error site.
            stacktrace,
            details: details.map(|details| *details),
        },
        // A stream error keeps its code: the caller can tell an abort apart.
        error @ (Error::StreamAborted { .. }
        | Error::StreamNotAllowed(_)
        | Error::StreamClosed(_)
        | Error::StreamInUse(_)) => ErrorBody {
            code: error.code().unwrap_or_default().to_string(),
            message: error.to_string(),
            stacktrace: None,
            details: None,
        },
        other => ErrorBody {
            code: "invocation_failed".to_string(),
            message: other.to_string(),
            details: None,
            // The SDK's own backtrace points at the dispatch loop, not at the
            // error site; it stays on the span, not on the wire.
            stacktrace: None,
        },
    }
}

/// The wire error of a failed deliver hook, as Node and Python answer it: a
/// call the hook made that failed, rethrown, keeps its code (`Remote`, and
/// [`Error::Timeout`] as `TIMEOUT`); anything else is `invocation_failed`.
pub(crate) fn deliver_error_body(error: Error) -> ErrorBody {
    match error {
        Error::Timeout => ErrorBody {
            code: TIMEOUT.to_string(),
            message: Error::Timeout.to_string(),
            stacktrace: None,
            details: None,
        },
        other => error_body(other),
    }
}

/// The code of a call that got no answer in time.
const TIMEOUT: &str = "TIMEOUT";

/// Who delivers a call of a function this worker hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// A local call: the host evaluates its observers and reports the
    /// matches.
    Local,
    /// A call routed by an `observe.v2` engine, which evaluates its
    /// observers' capture and filters: the host runs the function's match and
    /// deliver hooks, and its answer says how the call is delivered.
    Routed,
    /// A call routed by an engine without `observe.v2`, which delivers it.
    Engine,
}

/// How a routed call is delivered, as its `invocationresult` says
/// (decision 55).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// To every active observer whose capture and filters match: neither
    /// `matched` nor `delivered`.
    #[default]
    Every,
    /// To those of these observers, the ones the match hook matched, whose
    /// capture and filters match: `matched`, `[]` included.
    Matched(Vec<String>),
    /// By the function's deliver hook: `delivered: true`.
    Delivered,
}

impl Delivery {
    /// The answer's `matched` and `delivered`.
    pub(crate) fn into_wire(self) -> (Option<Vec<String>>, bool) {
        match self {
            Delivery::Every => (None, false),
            Delivery::Matched(ids) => (Some(ids), false),
            Delivery::Delivered => (None, true),
        }
    }
}

/// A call of a function this worker hosts, to run and deliver.
pub(crate) struct Hosted {
    pub handler: PayloadHandler,
    pub entry: Arc<FunctionEntry>,
    pub ctx: InvocationCtx,
    pub fx: Option<crate::context::FxBinding>,
    pub local_depth: u32,
    pub parent_cx: OtelContext,
    pub payload: Payload,
    pub route: Route,
    /// Someone reads the result (not a void call).
    pub answered: bool,
}

/// What a call of a function this worker hosts produced, once delivered.
pub(crate) struct Answer {
    pub pumps: Pumps,
    /// What the caller gets: the handler's outcome, or its deliver hook's.
    pub result: Result<Payload, ErrorBody>,
    /// How a routed call is delivered, which its `invocationresult` says.
    pub delivery: Delivery,
    /// The `execute <fn>` span's context, for the answer's trace headers.
    pub otel_cx: OtelContext,
}

/// Runs a deliver hook inside the call's invocation context and span; a
/// panic is an error.
async fn run_deliver_hook(
    hook: Arc<dyn ErasedDeliverHook>,
    call: Call,
    observers: Vec<Observer>,
    frame: Arc<Frame>,
    otel_cx: &OtelContext,
) -> Result<Value, Error> {
    use iii_helpers::observability::opentelemetry::trace::FutureExt as OtelFutureExt;
    let run = scope_frame(frame, async move { hook.deliver(call, observers).await });
    AssertUnwindSafe(run.with_context(otel_cx.clone()))
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| {
            Err(Error::Handler(format!(
                "on_observation_deliver panicked: {}",
                panic_message(&panic)
            )))
        })
}

fn observed_error(body: &ErrorBody) -> ObservedError {
    ObservedError {
        code: body.code.clone(),
        message: body.message.clone(),
    }
}

/// A call as a filter and a report see it, borrowed.
struct CallView<'a> {
    input: Option<&'a Value>,
    output: Option<&'a Value>,
    error: Option<&'a ObservedError>,
    caller: Option<&'a Caller>,
    metadata: Option<&'a Value>,
    success: bool,
}

impl<'a> CallView<'a> {
    fn of(call: &'a Call) -> Self {
        let success = call.status == InvocationStatus::Success;
        Self {
            input: Some(&call.input),
            output: call.output.as_ref().filter(|_| success),
            error: call.error.as_ref(),
            caller: call.caller.as_ref(),
            metadata: call.metadata.as_ref(),
            success,
        }
    }
}

/// What every report item of one call shares.
struct ReportCtx<'a> {
    entry: &'a FunctionEntry,
    invocation: &'a InvocationCtx,
    started_at_ms: u64,
    duration_ms: f64,
}

/// The observers of the function in `snapshot` that are active, accept the
/// call's status and whose filters match it, in id order, as the set's plan
/// for the call's status matches them: a scan of every observer, or the
/// observers the index of the status does not rule out, each filter
/// evaluated in full. The same observers as [`select`] over every observer
/// of the set. The call's `error` and `caller` are built only when a filter
/// of an observer of its status reads them.
fn select_compiled(
    function_id: &str,
    view: &CallView<'_>,
    snapshot: &CompiledSet,
) -> (Vec<String>, CaptureMask) {
    let plan = snapshot.plan(view.success);
    if plan == Plan::Nothing {
        return (Vec::new(), CaptureMask::default());
    }
    let parts = DocParts::of(snapshot.reads(view.success), view.error, view.caller);
    let doc = parts.doc(view.input, view.output, view.metadata);
    match (plan, snapshot.observers.as_slice()) {
        // A set that is one leaf is read as one slice.
        (Plan::Scan, Some(observers)) => scan(function_id, view.success, &doc, [observers]),
        (Plan::Scan, None) => scan(function_id, view.success, &doc, snapshot.observers.leaves()),
        _ => lookup(function_id, &doc, snapshot.accepting(view.success)),
    }
}

/// The observers of the function in `index` that are active and whose
/// filters match `doc`, in id order.
fn lookup(function_id: &str, doc: &Doc<'_>, index: &OutcomeIndex) -> (Vec<String>, CaptureMask) {
    let mut matched = Vec::new();
    let mut mask = CaptureMask::default();
    for (ById(obs), ()) in index.matches(doc) {
        if obs.function_id() == function_id && obs.is_active() {
            matched.push(obs.id().to_string());
            mask = mask.union(obs.mask());
        }
    }
    (matched, mask)
}

/// The observers of the function among `leaves` (a list, or the leaves of a
/// compiled set, each a slice) that are active, accept the call's status and
/// whose filters match it: each one evaluated.
fn select(
    function_id: &str,
    view: &CallView<'_>,
    leaves: &[&[Observer]],
) -> (Vec<String>, CaptureMask) {
    let candidate = |obs: &&Observer| candidate(obs, function_id, view.success);
    let mut roots = Roots::default();
    for leaf in leaves {
        for obs in leaf.iter().filter(candidate) {
            let read = obs.filter().roots();
            roots.error |= read.error;
            roots.caller |= read.caller;
        }
    }
    let parts = DocParts::of(roots, view.error, view.caller);
    scan(
        function_id,
        view.success,
        &parts.doc(view.input, view.output, view.metadata),
        leaves.iter().copied(),
    )
}

/// An observer of the function, active, whose `capture` fires on the call.
fn candidate(obs: &Observer, function_id: &str, success: bool) -> bool {
    obs.function_id() == function_id && obs.is_active() && obs.accepts(success)
}

/// The observers of the function among `leaves` that are active, accept a
/// call that ended with `success` (or not) and whose filters match `doc`:
/// each one evaluated.
fn scan<'a>(
    function_id: &str,
    success: bool,
    doc: &Doc<'_>,
    leaves: impl IntoIterator<Item = &'a [Observer]>,
) -> (Vec<String>, CaptureMask) {
    let mut matched = Vec::new();
    let mut mask = CaptureMask::default();
    for leaf in leaves {
        for obs in leaf.iter() {
            if candidate(obs, function_id, success) && obs.filter().matches(doc) {
                matched.push(obs.id().to_string());
                mask = mask.union(obs.mask());
            }
        }
    }
    (matched, mask)
}

/// A report item: the parts of the call `mask` captures. An item that
/// carries both the input and the output of a handler that returned its
/// input carries the value once (`output_is_input`).
fn item(
    report: &ReportCtx<'_>,
    view: &CallView<'_>,
    matched: Vec<String>,
    mask: CaptureMask,
) -> PendingItem {
    // A local stream's placeholder must not reach the wire: a report carries
    // it as a `StreamInfo`.
    let raw = |value: &Value| match crate::streams::report_form(value) {
        Some(value) => to_raw_value(&value).ok(),
        None => to_raw_value(value).ok(),
    };
    let input = view.input.filter(|_| mask.input);
    let output = view.output.filter(|_| mask.output);
    let output_is_input = matches!((input, output), (Some(i), Some(o)) if same_json(i, o));
    PendingItem {
        function_id: report.entry.id.clone(),
        namespace: report.entry.namespace().map(|ns| ns.to_string()),
        invocation_id: report.invocation.invocation_id.clone(),
        matched,
        status: if view.success {
            InvocationStatus::Success
        } else {
            InvocationStatus::Error
        },
        input: input.and_then(raw),
        output: output.filter(|_| !output_is_input).and_then(raw),
        error: view
            .error
            .filter(|_| mask.error)
            .and_then(|error| to_raw_value(error).ok()),
        caller: view.caller.filter(|_| mask.caller).and_then(report_caller),
        metadata: view.metadata.filter(|_| mask.metadata).and_then(raw),
        started_at_ms: report.started_at_ms,
        duration_ms: report.duration_ms,
        observe_depth: report.invocation.observe_depth,
        traceparent: report.invocation.traceparent.clone(),
        baggage: report.invocation.baggage.clone(),
        mask,
        output_is_input,
        seq: 0,
    }
}

/// The `caller` a report item carries: the call's context, without the
/// `worker_id` and `worker_name` the engine stamps itself; `None` for a call
/// made outside any handler.
fn report_caller(caller: &Caller) -> Option<Caller> {
    let caller = Caller {
        worker_id: None,
        worker_name: None,
        ..caller.clone()
    };
    (caller != Caller::default()).then_some(caller)
}

impl IIIClient {
    /// The local handler for a call, when the five local dispatch conditions
    /// (see [`Dispatch`](crate::protocol::Dispatch)) that depend on the
    /// function hold.
    pub(crate) fn local_target(
        &self,
        function_id: &str,
        namespace: Option<&str>,
    ) -> Option<(PayloadHandler, Arc<FunctionEntry>)> {
        let functions = self.functions();
        let data = functions.get(function_id)?;
        if !data.observe.local_dispatch() {
            return None;
        }
        let handler = data.handler.as_ref()?;
        let registered_in = data.observe.namespace()?;
        if namespace.unwrap_or(crate::protocol::DEFAULT_NAMESPACE) != registered_in.as_str() {
            return None;
        }
        Some((handler.clone(), data.observe.clone()))
    }

    /// The invocation context of a local call made from the current task.
    fn local_ctx(&self, function_id: &str, metadata: Option<Value>) -> InvocationCtx {
        let me = self.self_caller();
        with_current(|parent| InvocationCtx {
            function_id: function_id.to_string(),
            invocation_id: uuid::Uuid::new_v4().to_string(),
            caller: Some(Caller {
                function_id: parent.map(|p| p.function_id.clone()),
                invocation_id: parent.map(|p| p.invocation_id.clone()),
                parent: parent.and_then(|p| p.caller.as_ref()).and_then(parent_of),
                ..me
            }),
            activation: None,
            observe_depth: parent.map_or(0, |p| p.observe_depth),
            metadata,
            traceparent: None,
            baggage: None,
        })
    }

    /// Runs a function this worker hosts in-process. The handler gets the
    /// request's own payload (moved, so the caller's value is untouched by
    /// construction), the call returns the same result, error shape and
    /// timeout as a remote one, and a `void` call is spawned with its context.
    pub(crate) async fn invoke_local(
        &self,
        handler: PayloadHandler,
        entry: Arc<FunctionEntry>,
        mut request: CallRequest,
        metadata: Option<Value>,
    ) -> Result<Value, Error> {
        crate::streams::mark_transferred(&request.payload);
        let ctx = self.local_ctx(&request.function_id, metadata);
        let is_void = matches!(request.action, Some(CallAction::Void));
        // The sources the caller passes are the handler's now: sending one
        // again fails, as after a call through the engine.
        let sources = crate::streams::hand_off_sources(&mut request.payload);
        // The sinks the caller passes: the call resolves once they ended.
        let sinks = if is_void {
            Vec::new()
        } else {
            crate::streams::local_sinks(&request.payload)
        };
        let depth = local_depth() + 1;
        let timeout = Duration::from_millis(request.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS));
        let deadline = tokio::time::Instant::now() + timeout;
        let trace_error_details = entry.trace_error_details();
        let run = self.clone().run_local(
            handler,
            entry,
            ctx,
            depth,
            OtelContext::current(),
            request.payload,
            !is_void,
        );
        if is_void {
            tokio::spawn(async move {
                match run.await {
                    Err(err) if trace_error_details => {
                        tracing::warn!(error = %err, "error handling async invocation");
                    }
                    Err(err) => {
                        tracing::warn!(code = err.code(), "error handling async invocation");
                    }
                    Ok(_) => {}
                }
            });
            return Ok(Value::Null);
        }
        let mut run: std::pin::Pin<Box<dyn Future<Output = Result<Value, Error>> + Send>> =
            if depth % LOCAL_LEVELS_PER_TASK == 0 {
                let task = tokio::spawn(run);
                Box::pin(async move {
                    task.await.unwrap_or_else(|error| {
                        Err(Error::Handler(format!("local invocation stopped: {error}")))
                    })
                })
            } else {
                Box::pin(run)
            };
        let result = tokio::select! {
            biased;
            result = &mut run => result,
            _ = tokio::time::sleep(timeout) => {
                // Like a remote handler, the local one keeps running past the
                // caller's timeout; its outcome is still counted and reported.
                tokio::spawn(run);
                Err(Error::Timeout)
            }
        };
        // Ended without its handler (a timeout) or failed: what it did not
        // read of its sources is aborted, as a call's pipes are.
        if let Err(error) = &result {
            crate::streams::abort_sources(&sources, &error.to_string());
        }
        let result = crate::streams::settle_local_sinks(sinks, result, deadline).await;
        // Failed on its sinks (the handler succeeded): its sources are
        // aborted too. Those already aborted stay as they are.
        if let Err(error) = &result {
            crate::streams::abort_sources(&sources, &error.to_string());
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_local(
        self,
        handler: PayloadHandler,
        entry: Arc<FunctionEntry>,
        ctx: InvocationCtx,
        local_depth: u32,
        parent_cx: OtelContext,
        payload: Value,
        answered: bool,
    ) -> Result<Value, Error> {
        let mut hosted = self
            .run_hosted(Hosted {
                handler,
                entry,
                ctx,
                fx: None,
                local_depth,
                parent_cx,
                payload: Payload::Tree(payload),
                route: Route::Local,
                answered,
            })
            .await;
        hosted.pumps.mark_dispatched();
        hosted
            .result
            .map_err(Error::from)
            .and_then(Payload::into_value)
    }

    /// Runs the handler of a function this worker hosts, then delivers the
    /// call: iii's delivery, or the function's deliver hook. With no observer
    /// and no deliver hook, it only runs the handler; so does a routed call
    /// of a function without hooks, whose observers the engine evaluates.
    pub(crate) async fn run_hosted(&self, run: Hosted) -> Answer {
        let Hosted {
            handler,
            entry,
            ctx,
            fx,
            local_depth,
            parent_cx,
            payload,
            route,
            answered,
        } = run;
        let local = route == Route::Local;
        let delivers = route != Route::Engine && entry.delivers();
        let hook = delivers.then(|| entry.deliver_hook()).flatten();
        let matcher = delivers.then(|| entry.matcher()).flatten();
        if !delivers || (route == Route::Routed && hook.is_none() && matcher.is_none()) {
            // The handler alone. A routed call's answer says how it is
            // delivered: to every active observer, or, by a function whose
            // match hook has no observer here to match, to none.
            let delivery = if route == Route::Routed && !delivers && entry.has_match_hook() {
                Delivery::Matched(Vec::new())
            } else {
                Delivery::Every
            };
            let started = Instant::now();
            let metadata = ctx.metadata.clone();
            let executed = execute(
                self,
                parent_cx,
                payload,
                metadata,
                handler,
                ctx,
                fx,
                local_depth,
                answered,
                entry.trace_payloads(),
                entry.trace_error_details(),
            )
            .await;
            if local {
                entry
                    .stats
                    .record(executed.result.is_ok(), started.elapsed());
            }
            return Answer {
                pumps: executed.pumps,
                result: executed.result.map_err(error_body),
                delivery,
                otel_cx: executed.otel_cx,
            };
        }

        // Hooks and filters read trees.
        let payload = match payload.into_value() {
            Ok(payload) => payload,
            Err(error) => {
                return Answer {
                    pumps: Pumps::default(),
                    result: Err(error_body(error)),
                    delivery: Delivery::Every,
                    otel_cx: parent_cx,
                };
            }
        };
        let snapshot = entry.compiled();
        // What a filter reads, what a report carries and what a match or
        // deliver hook gets: only that is kept of the input, which the handler
        // owns. The filters of a routed call are the engine's.
        let keep_input = hook.is_some()
            || matcher.is_some()
            || (local && (snapshot.roots.input || snapshot.capture.input));
        let input = keep_input.then(|| payload.clone());
        let started_at_ms = now_ms();
        let started = Instant::now();
        let metadata = ctx.metadata.clone();
        let Executed {
            mut pumps,
            result,
            otel_cx,
            frame,
        } = execute(
            self,
            parent_cx,
            Payload::Tree(payload),
            metadata,
            handler,
            ctx,
            fx,
            local_depth,
            answered,
            entry.trace_payloads(),
            entry.trace_error_details(),
        )
        .await;
        let elapsed = started.elapsed();
        if local {
            entry.stats.record(result.is_ok(), elapsed);
        }
        let result = result.and_then(Payload::into_value).map_err(error_body);
        let invocation = frame.invocation();
        let report = ReportCtx {
            entry: &entry,
            invocation,
            started_at_ms,
            duration_ms: elapsed.as_secs_f64() * 1000.0,
        };

        if hook.is_none() && matcher.is_none() {
            // A local call, delivered by iii to every active observer whose
            // capture and filters match: the call's parts are read in place, and
            // the set's plan for the call's outcome scans its observers or
            // looks the call up in the outcome's index.
            let error = result.as_ref().err().map(observed_error);
            let view = CallView {
                input: input.as_ref(),
                output: result.as_ref().ok(),
                error: error.as_ref(),
                caller: invocation.caller.as_ref(),
                metadata: invocation.metadata.as_ref(),
                success: result.is_ok(),
            };
            self.report(&report, &view, select_compiled(&entry.id, &view, &snapshot));
            return Answer {
                pumps,
                result: result.map(Payload::Tree),
                delivery: Delivery::Every,
                otel_cx,
            };
        }

        let (output, handler_error) = match result {
            Ok(output) => (Some(output), None),
            Err(body) => (None, Some(body)),
        };
        let mut call = Call {
            function_id: entry.id.clone(),
            invocation_id: invocation.invocation_id.clone(),
            status: if handler_error.is_some() {
                InvocationStatus::Error
            } else {
                InvocationStatus::Success
            },
            input: input.unwrap_or(Value::Null),
            output,
            error: handler_error.as_ref().map(observed_error),
            handler_error,
            caller: invocation.caller.clone(),
            metadata: invocation.metadata.clone(),
        };
        let matched: Vec<Observer> = match &matcher {
            Some(matcher) => matcher.matching(&entry.id, &snapshot, &call),
            None => snapshot
                .observers
                .iter()
                .filter(|obs| obs.is_active())
                .cloned()
                .collect(),
        };

        let Some(hook) = hook else {
            // iii delivers the call to the observers the match hook matched
            // whose capture and filters match it: evaluated here for a local
            // call, by the engine for a routed one.
            let delivery = if local {
                let view = CallView::of(&call);
                self.report(&report, &view, select(&entry.id, &view, &[&matched]));
                Delivery::Every
            } else {
                Delivery::Matched(matched.iter().map(|obs| obs.id().to_string()).collect())
            };
            let result = match call.handler_error {
                Some(body) => Err(body),
                None => Ok(call.output.take().unwrap_or(Value::Null)),
            };
            return Answer {
                pumps,
                result: result.map(Payload::Tree),
                delivery,
                otel_cx,
            };
        };

        // The hook delivers the call itself: iii delivers nothing for it.
        // The hook receives the handler's stream references and may forward them.
        pumps.mark_dispatched();
        let mut hook_pumps = Pumps::default();
        let mut answer = run_deliver_hook(hook, call, matched, frame.clone(), &otel_cx).await;
        if let Ok(value) = &mut answer {
            if answered {
                match scope_frame(frame, crate::streams::prepare(self, value)).await {
                    Ok(pumps) => hook_pumps = pumps,
                    Err(error) => answer = Err(error),
                }
            } else {
                crate::streams::release(value);
            }
        }
        let result = answer.map_err(deliver_error_body);
        Answer {
            pumps: hook_pumps,
            result: result.map(Payload::Tree),
            delivery: Delivery::Delivered,
            otel_cx,
        }
    }

    /// Reports a local call's matches, `(ids, what they capture)`, when there
    /// are any.
    fn report(
        &self,
        report: &ReportCtx<'_>,
        view: &CallView<'_>,
        (matched, mask): (Vec<String>, CaptureMask),
    ) {
        if !matched.is_empty() {
            self.reporter().push(item(report, view, matched, mask));
        }
    }

    /// Sends what is due from the report buffer: items of functions the
    /// engine confirmed on this connection. The others wait (parked) for
    /// their confirmation, or are dropped when the function is gone.
    pub(crate) fn flush_reports(&self) {
        let epoch = self.connection_epoch();
        let v2 = self.engine_observes_v2();
        let frames = self.reporter().take_report_frames(
            |function_id| match self.function_entry(function_id) {
                None => Gate::Drop,
                Some(entry) if entry.confirmed_on(epoch) => Gate::Send,
                // Released: the engine accepts nothing of it.
                Some(entry) if entry.is_revoked() => Gate::Drop,
                Some(_) => Gate::Hold,
            },
            v2,
        );
        for frame in frames {
            if !self.is_running() {
                // the send path is closed: the frame would vanish
                self.reporter()
                    .count_items(&frame.functions, observe_codes::INACTIVE);
                continue;
            }
            let envelope = PreparedEnvelope::from_json(frame.json, None, None)
                .observe_family()
                .with_report_lease(frame.lease);
            if let Err(error) = self.send_prepared(envelope) {
                tracing::debug!(error = %error, "report frame not sent");
                self.reporter()
                    .count_items(&frame.functions, observe_codes::INACTIVE);
            }
        }
    }

    /// `localinvocationstats` for the window since `since`, when non-zero.
    pub(crate) fn send_stats(&self, since: Instant) {
        let functions: Vec<LocalFunctionStats> = self
            .functions()
            .values()
            .filter_map(|data| {
                let (count, errors, duration_ms_sum) = data.observe.stats.take();
                (count > 0).then(|| LocalFunctionStats {
                    function_id: data.message.id.clone(),
                    count,
                    errors,
                    duration_ms_sum,
                })
            })
            .collect();
        let dropped_reports: Vec<DroppedReportStats> = self
            .reporter()
            .take_drops()
            .into_iter()
            .map(|(function_id, reason, count)| DroppedReportStats {
                function_id,
                reason: reason.to_string(),
                count,
            })
            .collect();
        if functions.is_empty() && dropped_reports.is_empty() {
            return;
        }
        let _ = self.send_message(Message::LocalInvocationStats {
            window_ms: since.elapsed().as_millis() as u64,
            functions,
            dropped_reports,
        });
    }
}

/// Flushes reports (256 items or 5 ms) and sends stats (every 10 s) while the
/// worker runs. Runs on the connection's runtime.
pub(crate) async fn run_reporter(iii: IIIClient) {
    let reporter = iii.reporter();
    let mut stats = tokio::time::interval(STATS_INTERVAL);
    stats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    stats.tick().await;
    let mut window = Instant::now();
    while iii.is_running() {
        let deadline = if iii.is_connected() {
            reporter.deadline()
        } else {
            None
        };
        tokio::select! {
            _ = reporter.wake.notified() => {}
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                deadline.unwrap_or_else(Instant::now),
            )), if deadline.is_some() => {}
            _ = stats.tick() => {
                // Reports of a function the engine never confirmed again.
                let epoch = iii.connection_epoch();
                reporter.expire_parked(PARK_TIMEOUT, |function_id| {
                    iii.function_entry(function_id)
                        .is_some_and(|entry| entry.confirmed_on(epoch))
                });
                // Counted while disconnected or against an engine that does not
                // take them; sent from the next window an observe engine sees.
                if iii.is_connected() && iii.engine_observes() {
                    iii.send_stats(window);
                    window = Instant::now();
                }
                continue;
            }
        }
        if !iii.is_connected() {
            continue;
        }
        if reporter.deadline().is_some_and(|due| due <= Instant::now()) {
            iii.flush_reports();
        }
    }
}

#[cfg(test)]
mod tests {
    //! Matching of local calls against the evaluator: for seeded random
    //! observers (filters, capture, active or not) and calls, each
    //! outcome's index ([`lookup`]) and the set's plan ([`select_compiled`])
    //! select exactly what [`select`] over every observer of the set selects,
    //! in the same order and with the same capture, through adds,
    //! replacements and removals, and every version a call may hold keeps
    //! selecting what it held.
    //!
    //! Two corpora: the shared generator of `iii-filter`
    //! (`crates/iii-filter/tests/support/gen.rs`: every operator, nesting,
    //! `$any`, escaped keys, index segments, numbers near the integer / float
    //! boundaries, documents shaped by each filter), compared document by
    //! document; and an equality-heavy one written here, where many filters
    //! share paths and values of every root and calls respell them (`1` /
    //! `1.0` / `-0.0`, `"1"`, `true`, `null`, arrays and objects, absent
    //! paths), compared call by call as a local call is matched.

    use serde_json::{Map, Value, json};

    use super::*;
    use crate::filter_gen::{self as generator, Rng};
    use crate::observable::SCAN_MAX;
    use crate::observe::ObservedError;

    const FUNCTION: &str = "test::f";

    const PARTS: [&str; 5] = ["input", "output", "error", "caller", "metadata"];

    /// An observer of [`FUNCTION`] with `filters` and a random capture,
    /// active 9 times in 10. Three times in four it is announced as an
    /// engine with `observe.capture` announces it, with the `fires_on` its
    /// capture implies (`[]`, `input` or `output` fire on success, `error`
    /// on error); otherwise as an older engine does, without `fires_on` and
    /// with a random legacy `on` (absent, `success`, `error`, `complete`).
    fn observer(rng: &mut Rng, id: &str, filters: &Value, seq: u64) -> Observer {
        let capture: Vec<&str> = PARTS.into_iter().filter(|_| rng.chance(40)).collect();
        let mut view = json!({ "id": id, "target": "t", "filters": filters, "capture": capture });
        if rng.chance(75) {
            let success =
                capture.is_empty() || capture.iter().any(|p| matches!(*p, "input" | "output"));
            let error = capture.contains(&"error");
            let fires_on: Vec<&str> = [success.then_some("success"), error.then_some("error")]
                .into_iter()
                .flatten()
                .collect();
            view["fires_on"] = json!(fires_on);
        } else if let Some(on) =
            *rng.pick(&[None, Some("success"), Some("error"), Some("complete")])
        {
            view["on"] = json!(on);
        }
        Observer::test_view(view, seq, !rng.chance(10))
    }

    /// Ids in an order unrelated to the order observers are added in.
    fn id(n: usize) -> String {
        format!("o-{:04}", (n * 7_919) % 10_000)
    }

    /// What the scan of every observer and the index select agree on `doc`
    /// for a call that ended with `success`; returns how many observers the
    /// index evaluated and how many it selected.
    fn agree_on_doc(
        set: &CompiledSet,
        doc_value: &Value,
        success: bool,
        context: &str,
    ) -> (usize, usize) {
        let mut doc = Doc::from_value(doc_value);
        if !success {
            // A failed call has no output.
            doc.output = None;
        }
        let leaves: Vec<&[Observer]> = set.observers.leaves().collect();
        let expected = scan(FUNCTION, success, &doc, leaves.iter().copied());
        let got = lookup(FUNCTION, &doc, set.accepting(success));
        assert_eq!(
            got, expected,
            "{context}: success {success}, doc {doc_value}\n  index {:?}\n  scan  {:?}",
            got.0, expected.0
        );
        (set.accepting(success).candidates(&doc), expected.0.len())
    }

    fn valid(rng: &mut Rng) -> Value {
        loop {
            let src = generator::filter(rng);
            if iii_filter::Filter::parse(&src).is_ok() {
                return src;
            }
        }
    }

    #[test]
    fn the_index_selects_what_the_evaluator_selects_on_the_shared_generator() {
        let (mut docs, mut filed_on_error, mut selected_on_error) = (0usize, 0usize, 0usize);
        for seed in 0..150u64 {
            let mut rng = Rng::new(40_000 + seed);
            let count = 8 + rng.below(56);
            let sources: Vec<Value> = (0..count).map(|_| valid(&mut rng)).collect();
            let mut set = CompiledSet::default();
            for (n, src) in sources.iter().enumerate() {
                set = set.with(&observer(&mut rng, &id(n), src, n as u64));
            }
            assert_eq!(set.observers.len(), count);
            filed_on_error += set.on_error.len();
            for src in &sources {
                for _ in 0..6 {
                    let doc = generator::doc(&mut rng, src);
                    let success = rng.chance(70);
                    let (_, selected) = agree_on_doc(&set, &doc, success, &format!("seed {seed}"));
                    if !success {
                        selected_on_error += selected;
                    }
                    docs += 1;
                }
            }
        }
        assert!(docs > 25_000, "only {docs} documents");
        // Observers of failed calls are generated and selected, so the index
        // is compared on both outcomes.
        assert!(
            filed_on_error > 0 && selected_on_error > 0,
            "{filed_on_error} observers of failed calls, {selected_on_error} selected"
        );
    }

    /// Values equality filters and calls share: numbers in several
    /// spellings, strings that look like them, booleans, `null`.
    fn scalar(rng: &mut Rng) -> Value {
        let text = *rng.pick(&[
            "0",
            "-0",
            "0.0",
            "-0.0",
            "1",
            "1.0",
            "1e0",
            "-1",
            "2.5",
            "9007199254740992",
            "\"1\"",
            "\"\"",
            "\"a\"",
            "\"A\"",
            "\"é\"",
            "true",
            "false",
            "null",
        ]);
        serde_json::from_str(text).unwrap()
    }

    /// A string a typed part of a call holds (`error.code`, `caller.*`).
    fn word(rng: &mut Rng) -> String {
        (*rng.pick(&["a", "A", "1", "", "TIMEOUT", "checkout", "é"])).to_string()
    }

    /// A literal a filter holds: mostly a scalar, sometimes a container.
    fn literal(rng: &mut Rng, path: &str) -> Value {
        if rng.chance(6) {
            return json!([scalar(rng)]);
        }
        if rng.chance(4) {
            return json!({ "k": scalar(rng) });
        }
        if TYPED.contains(&path) && rng.chance(70) {
            return json!(word(rng));
        }
        scalar(rng)
    }

    /// The paths the corpus shares, of every root.
    const PATHS: &[&str] = &[
        "input.k",
        "input.k",
        "input.op",
        "input.row.status",
        "input.items.0",
        "output.k",
        "error.code",
        "caller.worker_name",
        "caller.function_id",
        "metadata.tenant",
    ];

    /// The paths of [`PATHS`] in a typed part of a call: strings only.
    const TYPED: &[&str] = &["error.code", "caller.worker_name", "caller.function_id"];

    /// A filter of one to three top-level clauses on shared paths: mostly
    /// `$eq` / `$in`, with other operators on the same or other paths, and
    /// now and then a combinator.
    fn equality_filter(rng: &mut Rng) -> Value {
        let mut clauses = Vec::new();
        for _ in 0..1 + rng.below(3) {
            let path = *rng.pick(PATHS);
            let operand = match rng.below(100) {
                0..45 => json!({ "$eq": literal(rng, path) }),
                45..63 => {
                    let items: Vec<Value> =
                        (0..1 + rng.below(4)).map(|_| literal(rng, path)).collect();
                    json!({ "$in": items })
                }
                63..70 => json!({ "$eq": literal(rng, path), "$ne": literal(rng, path) }),
                70..75 => json!({ "$in": [], "$exists": true }),
                75..80 => json!({ "$gte": json!(word(rng)) }),
                80..84 => json!({ "$nin": [literal(rng, path)] }),
                84..88 => json!({ "$exists": rng.chance(50) }),
                88..92 => json!({ "$prefix": word(rng) }),
                92..96 => json!({ "$any": { "$eq": literal(rng, path) } }),
                _ => {
                    let other = *rng.pick(PATHS);
                    clauses.push(json!({ "$or": [
                        { path: { "$eq": literal(rng, path) } },
                        { other: { "$eq": literal(rng, other) } },
                    ] }));
                    continue;
                }
            };
            let mut clause = Map::new();
            clause.insert(path.to_owned(), operand);
            clauses.push(Value::Object(clause));
        }
        if rng.chance(5) {
            let inner = clauses.pop().unwrap_or_else(|| json!({}));
            clauses.push(json!({ "$not": inner }));
        }
        json!({ "$and": clauses })
    }

    /// A value at a shared path of a call: mostly a scalar, sometimes a
    /// container.
    fn call_value(rng: &mut Rng) -> Value {
        match rng.below(100) {
            0..80 => scalar(rng),
            80..88 => json!([scalar(rng), scalar(rng)]),
            88..94 => json!({ "k": scalar(rng) }),
            _ => json!([]),
        }
    }

    /// One local call's parts: `input`, `output`, `error`, `caller` and
    /// `metadata`, each path present 7 times in 10.
    struct Parts {
        input: Value,
        output: Value,
        error: ObservedError,
        caller: Caller,
        metadata: Option<Value>,
        success: bool,
    }

    fn call(rng: &mut Rng) -> Parts {
        let mut input = json!({});
        for key in ["k", "op"] {
            if rng.chance(70) {
                input[key] = call_value(rng);
            }
        }
        if rng.chance(70) {
            input["row"] = json!({ "status": call_value(rng) });
        }
        if rng.chance(70) {
            input["items"] = if rng.chance(50) {
                json!([call_value(rng)])
            } else {
                json!({ "0": call_value(rng) })
            };
        }
        let mut output = json!({});
        if rng.chance(70) {
            output["k"] = call_value(rng);
        }
        let mut words = || rng.chance(70).then(|| word(rng));
        let caller = Caller {
            worker_name: words(),
            function_id: words(),
            ..Caller::default()
        };
        Parts {
            input,
            output: if rng.chance(10) { json!(null) } else { output },
            error: ObservedError {
                code: word(rng),
                message: word(rng),
            },
            caller,
            metadata: rng.chance(70).then(|| json!({ "tenant": call_value(rng) })),
            success: rng.chance(60),
        }
    }

    /// What [`select`] over every observer, [`select_compiled`] and the
    /// index of the call's outcome select agree on `parts`, as a local call
    /// is matched (its `error` and `caller` serialized only when an observer
    /// of its outcome reads them); returns how many observers the index
    /// evaluated and how many it selected.
    fn agree_on_call(set: &CompiledSet, parts: &Parts, context: &str) -> (usize, usize) {
        let view = CallView {
            input: Some(&parts.input),
            output: parts.success.then_some(&parts.output),
            error: (!parts.success).then_some(&parts.error),
            caller: Some(&parts.caller).filter(|caller| **caller != Caller::default()),
            metadata: parts.metadata.as_ref(),
            success: parts.success,
        };
        let leaves: Vec<&[Observer]> = set.observers.leaves().collect();
        let expected = select(FUNCTION, &view, &leaves);
        let context = format!(
            "{context}: success {}, input {}, output {}, error {:?}, caller {:?}, metadata {:?}",
            parts.success, parts.input, parts.output, parts.error, parts.caller, parts.metadata
        );
        assert_eq!(
            select_compiled(FUNCTION, &view, set),
            expected,
            "{context}, plan {:?}",
            set.plan(parts.success)
        );
        let doc_parts = DocParts::of(set.reads(parts.success), view.error, view.caller);
        let doc = doc_parts.doc(view.input, view.output, view.metadata);
        let index = set.accepting(parts.success);
        assert_eq!(lookup(FUNCTION, &doc, index), expected, "{context}, index");
        (index.candidates(&doc), expected.0.len())
    }

    #[test]
    fn the_index_selects_what_the_evaluator_selects_on_shared_paths_and_values() {
        let (mut evaluated, mut held, mut selected_on_error) = (0usize, 0usize, 0usize);
        for seed in 0..40u64 {
            let mut rng = Rng::new(50_000 + seed);
            let count = 50 + rng.below(250);
            let mut set = CompiledSet::default();
            for n in 0..count {
                let filters = equality_filter(&mut rng);
                set = set.with(&observer(&mut rng, &id(n), &filters, n as u64));
            }
            assert!(
                !set.on_error.is_empty(),
                "seed {seed}: no observer of failed calls"
            );
            for _ in 0..200 {
                let parts = call(&mut rng);
                let (candidates, selected) = agree_on_call(&set, &parts, &format!("seed {seed}"));
                evaluated += candidates;
                held += count;
                if !parts.success {
                    selected_on_error += selected;
                }
            }
        }
        // Most observers are indexed, and a lookup rules most of them out.
        assert!(
            evaluated * 3 < held,
            "the index evaluated {evaluated} filters where a scan evaluates {held}"
        );
        assert!(selected_on_error > 0, "no failed call selected an observer");
    }

    /// The roots the filters of `held`'s observers of an outcome read, and
    /// the plan a set of `held` has for it, counted from scratch.
    fn expected_reads_and_plan(held: &[Observer], success: bool) -> (Roots, Plan) {
        let mut reads = Roots::default();
        let (mut of_outcome, mut scanned) = (0, 0);
        for obs in held.iter().filter(|obs| obs.accepts(success)) {
            let read = obs.filter().roots();
            reads.input |= read.input;
            reads.output |= read.output;
            reads.error |= read.error;
            reads.caller |= read.caller;
            reads.metadata |= read.metadata;
            of_outcome += 1;
            scanned += usize::from(!obs.indexed());
        }
        let plan = if of_outcome == 0 {
            Plan::Nothing
        } else if held.len() <= SCAN_MAX || scanned * 2 > held.len() {
            Plan::Scan
        } else {
            Plan::Index
        };
        (reads, plan)
    }

    /// Adds, replacements (another filter, another capture)
    /// and removals keep the index exact, and the roots and plan of each
    /// outcome, and every version a call may have loaded keeps selecting
    /// what it held.
    #[test]
    fn changes_keep_the_index_exact_and_every_version_intact() {
        for seed in 0..30u64 {
            let mut rng = Rng::new(60_000 + seed);
            let mut set = CompiledSet::default();
            let mut held: Vec<Observer> = Vec::new();
            let mut versions: Vec<CompiledSet> = Vec::new();
            let (mut error_filed, mut legacy_on_error) = (0usize, 0usize);
            for step in 0..500u64 {
                let n = rng.below(100);
                let at = held.iter().position(|obs| obs.id() == id(n));
                if rng.chance(35) {
                    if let Some(at) = at {
                        let gone = held.remove(at);
                        set = set.without(&gone).expect("held");
                    } else {
                        let absent = observer(&mut rng, &id(n), &json!({}), step);
                        assert!(set.without(&absent).is_none());
                    }
                } else {
                    let filters = if rng.chance(50) {
                        equality_filter(&mut rng)
                    } else {
                        valid(&mut rng)
                    };
                    let obs = observer(&mut rng, &id(n), &filters, step);
                    set = set.with(&obs);
                    match at {
                        Some(at) => held[at] = obs,
                        None => held.push(obs),
                    }
                }
                assert_eq!(set.observers.len(), held.len());
                let filed = |success: bool| held.iter().filter(|obs| obs.accepts(success)).count();
                assert_eq!(set.on_success.len(), filed(true), "seed {seed} step {step}");
                assert_eq!(set.on_error.len(), filed(false), "seed {seed} step {step}");
                error_filed += filed(false);
                legacy_on_error += held
                    .iter()
                    .filter(|obs| obs.view().fires_on.is_none() && obs.accepts(false))
                    .count();
                for success in [true, false] {
                    assert_eq!(
                        (set.reads(success), set.plan(success)),
                        expected_reads_and_plan(&held, success),
                        "seed {seed} step {step} success {success}"
                    );
                }
                for _ in 0..3 {
                    let parts = call(&mut rng);
                    agree_on_call(&set, &parts, &format!("seed {seed} step {step}"));
                }
                if step % 50 == 0 {
                    versions.push(set.clone());
                }
            }
            // Observers of failed calls are generated, some announced with a
            // legacy `on` (no `fires_on`), so both outcomes and both
            // announcements are compared.
            assert!(error_filed > 0, "seed {seed}: no observer of failed calls");
            assert!(
                legacy_on_error > 0,
                "seed {seed}: no legacy `on` observer of failed calls"
            );
            for (n, version) in versions.iter().enumerate() {
                for _ in 0..20 {
                    let parts = call(&mut rng);
                    agree_on_call(version, &parts, &format!("seed {seed} version {n}"));
                }
            }
        }
    }

    /// A local call of a function whose 1,000 observers each filter on their
    /// own `input.tenant` evaluates one filter.
    #[test]
    fn one_of_a_thousand_equality_observers_is_one_evaluation() {
        let mut set = CompiledSet::default();
        for n in 0..1_000u64 {
            set = set.with(&Observer::test_view(
                json!({ "id": format!("tenant-{n:04}"), "target": "t",
                        "filters": { "$and": [{ "input.tenant": { "$eq": format!("t{n}") } }] } }),
                n,
                true,
            ));
        }
        let input = json!({ "tenant": "t417" });
        let view = CallView {
            input: Some(&input),
            output: None,
            error: None,
            caller: None,
            metadata: None,
            success: true,
        };
        assert_eq!(set.plan(true), Plan::Index);
        assert_eq!(select_compiled(FUNCTION, &view, &set).0, ["tenant-0417"]);
        let doc = Doc {
            input: Some(&input),
            ..Doc::default()
        };
        assert_eq!(set.on_success.candidates(&doc), 1);
        assert!(set.on_error.is_empty(), "no observer of failed calls");
    }

    /// An active observer of [`FUNCTION`] with `filters`, firing on `on`:
    /// `success` (the default capture), `error` (`[error]`) or `complete`
    /// (`[input, error]`), announced as an engine with `observe.capture`
    /// announces it, with its `fires_on`.
    fn with_filters(id: &str, on: &str, filters: Value) -> Observer {
        let (capture, fires) = match on {
            "error" => (json!(["error"]), json!(["error"])),
            "complete" => (json!(["input", "error"]), json!(["success", "error"])),
            _ => (
                json!(["input", "output", "caller", "metadata"]),
                json!(["success"]),
            ),
        };
        Observer::test_view(
            json!({ "id": id, "target": "t", "capture": capture, "fires_on": fires, "filters": filters }),
            0,
            true,
        )
    }

    fn set_of(observers: impl IntoIterator<Item = Observer>) -> CompiledSet {
        observers
            .into_iter()
            .fold(CompiledSet::default(), |set, obs| set.with(&obs))
    }

    /// An observer is indexed when its filter's top-level `$and` holds an
    /// `$eq` of a scalar, or an `$in` of scalars, on a path of the call.
    #[test]
    fn an_observer_is_indexed_when_the_index_files_its_filter() {
        for (filters, indexed) in [
            (json!({ "input.k": { "$eq": 1 } }), true),
            (json!({ "caller.worker_name": { "$eq": "w" } }), true),
            (
                json!({ "input.k": { "$in": ["a", null] }, "input.n": { "$gt": 1 } }),
                true,
            ),
            (json!({ "input.k": { "$eq": [1] } }), false),
            (json!({ "input.k": { "$in": [] } }), false),
            (json!({ "input.k": { "$in": [1, { "a": 1 }] } }), false),
            (json!({ "$or": [{ "input.k": { "$eq": 1 } }] }), false),
            (json!({ "input.k": { "$any": { "$eq": 1 } } }), false),
            (json!({ "input.k": { "$gte": 1 } }), false),
            (json!({}), false),
        ] {
            let obs = with_filters("o", "success", filters.clone());
            assert_eq!(obs.indexed(), indexed, "{filters}");
            let set = set_of([obs]);
            assert_eq!(
                set.on_success.candidates(&Doc::default()),
                usize::from(!indexed),
                "{filters}: the index scans it on every call"
            );
        }
    }

    /// A set of at most [`SCAN_MAX`] observers is scanned, and so is one in
    /// which more than half are observers of the call's outcome that the
    /// index files under no condition; any other set is matched through the
    /// index of the call's outcome, and an outcome no observer accepts has
    /// nothing to match. Each plan selects what a scan of every observer
    /// selects.
    #[test]
    fn a_set_is_scanned_when_small_or_mostly_unindexed_and_indexed_otherwise() {
        let keyed = |n: usize| {
            with_filters(
                &format!("k-{n:04}"),
                "success",
                json!({ "input.k": { "$eq": n } }),
            )
        };
        let unfiltered = |n: usize| with_filters(&format!("u-{n:04}"), "success", json!({}));
        let ranged = |n: usize| {
            with_filters(
                &format!("r-{n:04}"),
                "error",
                json!({ "input.k": { "$gte": n } }),
            )
        };

        let small = set_of((0..SCAN_MAX).map(keyed));
        assert_eq!(small.plan(true), Plan::Scan);
        assert_eq!(
            small.plan(false),
            Plan::Nothing,
            "no observer of failed calls"
        );
        let large = small.with(&keyed(SCAN_MAX));
        assert_eq!(large.plan(true), Plan::Index);
        let first = large.observers.get("k-0000").expect("held").clone();
        assert_eq!(large.without(&first).expect("held").plan(true), Plan::Scan);

        // Half of the set unindexed: the index still rules out the rest.
        let half = (0..=SCAN_MAX).fold(large.clone(), |set, n| set.with(&unfiltered(n)));
        assert_eq!(half.observers.len(), 2 * (SCAN_MAX + 1));
        assert_eq!(half.plan(true), Plan::Index);
        let most = half.with(&unfiltered(SCAN_MAX + 1));
        assert_eq!(
            most.plan(true),
            Plan::Scan,
            "the index would scan most of it"
        );

        // Deeper than one leaf, unfiltered.
        let deep = set_of((0..300).map(unfiltered));
        assert!(deep.observers.as_slice().is_none(), "several leaves");
        assert_eq!(deep.plan(true), Plan::Scan);

        // Unindexed observers of the other outcome do not count.
        let mixed = set_of((0..100).map(ranged).chain((0..20).map(keyed)));
        assert_eq!(
            mixed.plan(true),
            Plan::Index,
            "every observer of success indexed"
        );
        assert_eq!(
            mixed.plan(false),
            Plan::Scan,
            "every observer of error scanned"
        );

        let error = ObservedError {
            code: "E".into(),
            message: "m".into(),
        };
        for set in [&small, &large, &half, &most, &deep, &mixed] {
            let leaves: Vec<&[Observer]> = set.observers.leaves().collect();
            for (input, success) in [
                (json!({ "k": 3 }), true),
                (json!({ "k": SCAN_MAX }), true),
                (json!({ "k": 50 }), false),
                (json!({}), true),
                (json!({}), false),
            ] {
                let view = CallView {
                    input: Some(&input),
                    output: success.then_some(&input),
                    error: (!success).then_some(&error),
                    caller: None,
                    metadata: None,
                    success,
                };
                assert_eq!(
                    select_compiled(FUNCTION, &view, set),
                    select(FUNCTION, &view, &leaves),
                    "{input} success {success}, plan {:?}",
                    set.plan(success)
                );
            }
        }
    }

    /// A local call builds its `error` and `caller` only when a filter of an
    /// observer of its outcome reads them: a call that succeeded does not
    /// serialize its caller for an observer of failed calls, as observers
    /// come, change their capture and go.
    #[test]
    fn a_call_builds_what_the_observers_of_its_outcome_read() {
        let by_caller = |on: &str| {
            with_filters(
                "by-caller",
                on,
                json!({ "caller.worker_name": { "$eq": "w" } }),
            )
        };
        let set = set_of([
            by_caller("error"),
            with_filters("a", "success", json!({ "input.n": { "$eq": 1 } })),
            with_filters("b", "success", json!({ "input.n": { "$eq": 2 } })),
        ]);
        assert!(set.roots.caller, "a filter of the set reads it");
        assert!(set.reads(true).input && !set.reads(true).caller);
        assert!(set.reads(false).caller && !set.reads(false).input);

        let caller = Caller {
            worker_name: Some("w".into()),
            ..Caller::default()
        };
        let error = ObservedError {
            code: "E".into(),
            message: "m".into(),
        };
        let built = |set: &CompiledSet, success: bool| {
            let error = (!success).then_some(&error);
            DocParts::of(set.reads(success), error, Some(&caller))
                .doc(None, None, None)
                .caller
                .is_some()
        };
        assert!(!built(&set, true), "a call that succeeded");
        assert!(built(&set, false), "a call that failed");
        let input = json!({ "n": 1 });
        let view = CallView {
            input: Some(&input),
            output: Some(&input),
            error: None,
            caller: Some(&caller),
            metadata: None,
            success: true,
        };
        assert_eq!(select_compiled(FUNCTION, &view, &set).0, ["a"]);

        // The same observer, of every call, then gone.
        let complete = by_caller("complete");
        let set = set.with(&complete);
        assert!(built(&set, true) && built(&set, false));
        let set = set.without(&complete).expect("held");
        assert!(!built(&set, true) && !built(&set, false));
        assert!(!set.roots.caller && set.reads(true).input);
    }

    /// Without a predicate a function records every call's payloads; with
    /// one, those of the inputs it admits; a predicate that panics, none.
    #[test]
    fn a_function_records_the_payloads_its_predicate_admits() {
        let records =
            |rule: Option<&TracePayloads>, input: &Value| records_payloads(true, true, rule, input);
        let input = json!({ "db": "private" });
        assert!(records(None, &input));
        assert!(!records(Some(&TracePayloads::Never), &input));
        let by_db = TracePayloads::When(Arc::new(|input: &Value| input["db"] == "public"));
        assert!(!records(Some(&by_db), &input));
        assert!(records(Some(&by_db), &json!({ "db": "public" })));
        let panics = TracePayloads::When(Arc::new(|_: &Value| panic!("a predicate that panics")));
        assert!(!records(Some(&panics), &input));
    }

    /// `III_DISABLE_TRACE_PAYLOADS` and an unrecorded span come first: no
    /// payloads, whatever the function says, and its predicate is not run.
    #[test]
    fn the_process_and_the_span_decide_before_the_function() {
        let input = json!({ "db": "public" });
        assert!(!records_payloads(true, false, None, &input));
        assert!(!records_payloads(false, true, None, &input));
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = {
            let asked = asked.clone();
            TracePayloads::When(Arc::new(move |_: &Value| {
                asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                true
            }))
        };
        assert!(!records_payloads(true, false, Some(&counted), &input));
        assert!(!records_payloads(false, true, Some(&counted), &input));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(records_payloads(true, true, Some(&counted), &input));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
