//! The worker: its connection, its functions and its calls.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iii_helpers::observability::{
    extract_context,
    opentelemetry::{
        Context as OtelContext,
        trace::{FutureExt as _, TraceContextExt as _},
    },
};
use iii_sdk::{
    CallAction, CallRequest, IIIClient, InitOptions, InvocationCtx, RegisterFunction,
    WorkerIdentityMode,
    runtime::{FunctionRef, IIIConnectionState, WorkerMetadata},
};
use serde_json::Value;

use crate::error::{IiiError, parse};
use crate::observe::{self, ObserveOptions, ObserveSource, Observer};
use crate::streams::{StreamPipe, StreamReader, StreamWriter};

/// How the worker presents itself to the engine.
#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct WorkerOptions {
    /// The worker's name, shown in the console and in `engine::workers::list`.
    /// To reclaim a suspended observer, reuse its id, worker name and
    /// namespace on restart. Absent: `hostname:pid`. A
    /// supervisor's `III_WORKER_NAME` overrides it.
    #[uniffi(default)]
    pub name: Option<String>,
    /// The namespace the worker, its functions and its calls belong to.
    /// Absent: the engine's default.
    #[uniffi(default)]
    pub namespace: Option<String>,
    /// One line on what the worker does.
    #[uniffi(default)]
    pub description: Option<String>,
    /// Headers for the WebSocket handshake, such as `Authorization`.
    #[uniffi(default)]
    pub headers: HashMap<String, String>,
    /// The runtime reported to the engine, such as `swift` or `kotlin`.
    /// Absent: `rust`.
    #[uniffi(default)]
    pub runtime: Option<String>,
}

/// A function's description for the engine, the console and agents.
#[derive(Debug, Clone, Default, uniffi::Record)]
pub struct FunctionOptions {
    #[uniffi(default)]
    pub description: Option<String>,
    /// JSON Schema of the input.
    #[uniffi(default)]
    pub request_format: Option<String>,
    /// JSON Schema of the result.
    #[uniffi(default)]
    pub response_format: Option<String>,
    /// JSON metadata.
    #[uniffi(default)]
    pub metadata: Option<String>,
}

/// How a call is made.
#[derive(Clone, Default, uniffi::Record)]
pub struct CallOptions {
    /// The namespace the function is resolved in. Absent: this worker's.
    /// Say `default` to reach the engine's default from a namespaced worker.
    #[uniffi(default)]
    pub namespace: Option<String>,
    /// Fail with `TIMEOUT` after this long. Absent: the SDK's default (30 s).
    #[uniffi(default)]
    pub timeout_ms: Option<u64>,
    /// JSON metadata the handler receives beside the payload.
    #[uniffi(default)]
    pub metadata: Option<String>,
    /// Inside a handler, pass its invocation to generated call, callVoid
    /// and enqueue methods. This carries the caller, observe depth and
    /// trace to the SDK. Only the typed call and callVoid helpers infer it.
    #[uniffi(default)]
    pub within: Option<Arc<Invocation>>,
    /// The W3C `traceparent` of the app's span the call belongs to. Absent:
    /// the trace of `within`, if any. An invalid one fails the call before
    /// it is sent.
    #[uniffi(default)]
    pub traceparent: Option<String>,
}

/// The worker's connection to the engine.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
    /// Stopped for good, after a fatal rejection.
    Failed,
}

impl From<IIIConnectionState> for ConnectionState {
    fn from(state: IIIConnectionState) -> Self {
        match state {
            IIIConnectionState::Disconnected => Self::Disconnected,
            IIIConnectionState::Connecting => Self::Connecting,
            IIIConnectionState::Connected => Self::Connected,
            IIIConnectionState::Reconnecting => Self::Reconnecting,
            IIIConnectionState::Failed => Self::Failed,
        }
    }
}

/// One call of a function this worker registered.
#[derive(uniffi::Object)]
pub struct Invocation {
    payload: String,
    metadata: Option<String>,
    context: Option<InvocationCtx>,
}

#[uniffi::export]
impl Invocation {
    /// The input, as JSON.
    pub fn payload(&self) -> String {
        self.payload.clone()
    }

    /// The caller's metadata, as JSON, when it sent any.
    pub fn metadata(&self) -> Option<String> {
        self.metadata.clone()
    }

    /// The function called.
    pub fn function_id(&self) -> Option<String> {
        self.context.as_ref().map(|ctx| ctx.function_id.clone())
    }

    /// This invocation's id.
    pub fn invocation_id(&self) -> Option<String> {
        self.context.as_ref().map(|ctx| ctx.invocation_id.clone())
    }

    /// Who made the call, as JSON (`worker_id`, `worker_name`,
    /// `function_id`, `invocation_id`), when the engine said.
    pub fn caller(&self) -> Option<String> {
        self.context
            .as_ref()
            .and_then(|ctx| ctx.caller.as_ref())
            .and_then(|caller| serde_json::to_string(caller).ok())
    }

    /// The W3C `traceparent` of this invocation, when it has a trace. Calls
    /// made within the invocation carry it.
    pub fn traceparent(&self) -> Option<String> {
        self.context
            .as_ref()
            .and_then(|ctx| ctx.traceparent.clone())
    }
}

/// A function's handler, written in Swift or Kotlin.
#[uniffi::export(with_foreign)]
#[async_trait::async_trait]
pub trait FunctionHandler: Send + Sync {
    /// Answers one call with a JSON result. Return `IiiError.Remote` to
    /// answer with a code of your own; any other error answers
    /// `invocation_failed`.
    async fn handle(&self, invocation: Arc<Invocation>) -> Result<String, IiiError>;
}

/// A function this worker registered.
#[derive(uniffi::Object)]
pub struct FunctionRegistration {
    function: FunctionRef,
    registered: Arc<Mutex<HashSet<String>>>,
    unregistered: std::sync::atomic::AtomicBool,
}

#[uniffi::export]
impl FunctionRegistration {
    /// The function's id.
    pub fn id(&self) -> String {
        self.function.id.clone()
    }

    /// Removes the local handler and queues removal on the engine.
    /// This returns without waiting for an engine acknowledgement.
    pub fn unregister(&self) {
        // Only the first call: the SDK unregisters by id, so a second one
        // would remove a newer registration of the same id.
        if self
            .unregistered
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        self.function.unregister();
        self.registered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.function.id);
    }
}

/// A worker connected to an iii engine. It connects in the background,
/// reconnects on its own and registers its functions and observers again
/// on every connection, until `shutdown`. As in the Rust SDK, releasing the
/// object does not disconnect it: call `shutdown`.
#[derive(uniffi::Object)]
pub struct Worker {
    client: IIIClient,
    /// The ids registered and not unregistered: the Rust SDK panics on a
    /// second registration of one, so it is refused here first.
    registered: Arc<Mutex<HashSet<String>>>,
}

#[uniffi::export(async_runtime = "tokio")]
impl Worker {
    /// Connects to the engine at `url`, such as `ws://127.0.0.1:49134`.
    /// Returns at once; calls wait for the connection. Fails only for a
    /// namespace that is blank.
    #[uniffi::constructor]
    pub fn connect(url: String, options: WorkerOptions) -> Result<Arc<Self>, IiiError> {
        if options
            .namespace
            .as_deref()
            .is_some_and(|namespace| namespace.trim().is_empty())
        {
            return Err(IiiError::Other {
                detail:
                    "namespace is empty: give it a name, or leave it unset for the engine's default"
                        .into(),
            });
        }
        let mut metadata = WorkerMetadata::default();
        if let Some(runtime) = options.runtime {
            metadata.runtime = runtime;
        }
        if let Some(name) = options.name {
            metadata.name = name;
        }
        metadata.description = options.description;
        let client = iii_sdk::register_worker(
            &url,
            InitOptions {
                metadata: Some(metadata),
                headers: (!options.headers.is_empty()).then_some(options.headers),
                otel: None,
                namespace: options.namespace,
                // As in every SDK: a supervisor's III_WORKER_NAME overrides the
                // name, and III_NAMESPACE applies when no namespace is given (an app
                // has neither, so nothing changes).
                identity: WorkerIdentityMode::Managed,
            },
        );
        Ok(Arc::new(Self {
            client,
            registered: Arc::default(),
        }))
    }

    /// Registers a function others can call as `function_id` (in this
    /// worker's namespace).
    pub fn register_function(
        &self,
        function_id: String,
        options: FunctionOptions,
        handler: Arc<dyn FunctionHandler>,
    ) -> Result<Arc<FunctionRegistration>, IiiError> {
        if function_id.trim().is_empty() {
            return Err(IiiError::Other {
                detail: "a function id must not be empty".into(),
            });
        }
        // On local rejection the SDK returns a no-op FunctionRef and drops
        // the callback. Track this registration separately because callers
        // can retain the handler or share it across functions.
        let handler = Arc::new(handler);
        let callback = Arc::downgrade(&handler);
        let mut registration =
            RegisterFunction::new_async(move |payload: Value, metadata: Option<Value>| {
                let handler = handler.clone();
                async move {
                    let context = iii_sdk::current_invocation();
                    let invocation = Arc::new(Invocation {
                        payload: payload.to_string(),
                        metadata: metadata.map(|metadata| metadata.to_string()),
                        context,
                    });
                    let result = handler.handle(invocation).await?;
                    if result.trim().is_empty() {
                        return Ok(Value::Null);
                    }
                    serde_json::from_str::<Value>(&result).map_err(|error| {
                        iii_sdk::Error::Handler(format!(
                            "the handler's result is not JSON: {error}"
                        ))
                    })
                }
            });
        if let Some(description) = options.description {
            registration = registration.description(description);
        }
        if let Some(schema) = options.request_format {
            registration = registration.request_format(parse(&schema)?);
        }
        if let Some(schema) = options.response_format {
            registration = registration.response_format(parse(&schema)?);
        }
        if let Some(metadata) = options.metadata {
            registration = registration.metadata(parse(&metadata)?);
        }
        // Reserve after validation. Never hold the lock across the SDK call:
        // rejection can drop the last reference to a foreign handler.
        if !self
            .registered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(function_id.clone())
        {
            return Err(IiiError::Other {
                detail: format!(
                    "{function_id} is already registered by this worker: unregister it first"
                ),
            });
        }
        let function = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.client
                .register_function(function_id.clone(), registration)
        }));
        let function = match function {
            Ok(function) if callback.upgrade().is_some() => function,
            rejected => {
                self.registered
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&function_id);
                return Err(IiiError::Other {
                    detail: if rejected.is_err() {
                        format!("{function_id} could not be registered")
                    } else {
                        format!("the SDK rejected the registration of {function_id}")
                    },
                });
            }
        };
        Ok(Arc::new(FunctionRegistration {
            function,
            registered: self.registered.clone(),
            unregistered: Default::default(),
        }))
    }

    /// Calls a function and returns its JSON result.
    pub async fn call(
        &self,
        function_id: String,
        payload: String,
        options: CallOptions,
    ) -> Result<String, IiiError> {
        let result = self.send(function_id, payload, None, options).await?;
        Ok(result.to_string())
    }

    /// Calls a function without waiting for it: fire-and-forget
    /// (`CallAction::Void`). Emitting an event is a void call of the function
    /// its observers observe. (Not `trigger`: in the other SDKs that is the
    /// old name of `call`, which waits for the result.)
    pub async fn call_void(
        &self,
        function_id: String,
        payload: String,
        options: CallOptions,
    ) -> Result<(), IiiError> {
        self.send(function_id, payload, Some(CallAction::Void), options)
            .await?;
        Ok(())
    }

    /// Hands the call to the named queue of the `queue` worker, which runs
    /// it with retries. Returns the queue's receipt as JSON.
    pub async fn enqueue(
        &self,
        function_id: String,
        payload: String,
        queue: String,
        options: CallOptions,
    ) -> Result<String, IiiError> {
        let result = self
            .send(
                function_id,
                payload,
                Some(CallAction::Enqueue { queue }),
                options,
            )
            .await?;
        Ok(result.to_string())
    }

    /// Runs `target_function_id` whenever the source function runs, with
    /// the call as its payload. This is how a worker subscribes to an event.
    pub fn observe(
        &self,
        source: ObserveSource,
        target_function_id: String,
        options: ObserveOptions,
    ) -> Result<Arc<Observer>, IiiError> {
        observe::observe(&self.client, source, target_function_id, options)
    }

    /// Makes a pipe in the engine: put one end's ref in a payload and use
    /// the other end here.
    pub async fn pipe(&self) -> Result<Arc<StreamPipe>, IiiError> {
        Ok(StreamPipe::new(self.client.pipe().await?))
    }

    /// The read end a stream ref stands for: a ref with `"direction":
    /// "read"` from a payload or a result. A ref from the handler's own
    /// payload is closed with the handler, as in the Rust SDK; any other is
    /// open until it is read to the end or cancelled.
    pub fn stream_reader(&self, stream_ref: String) -> Result<Arc<StreamReader>, IiiError> {
        let channel = serde_json::from_str(&stream_ref)?;
        Ok(StreamReader::new(iii_sdk::InputStream::from_ref(
            channel,
            &self.client,
        )?))
    }

    /// The write end a stream ref stands for: a ref with `"direction":
    /// "write"` from a payload.
    pub fn stream_writer(&self, stream_ref: String) -> Result<Arc<StreamWriter>, IiiError> {
        let stream: iii_sdk::OutputStream = serde_json::from_str(&stream_ref)?;
        stream.bind(&self.client);
        Ok(StreamWriter::new(stream))
    }

    /// The connection's state now.
    pub fn connection_state(&self) -> ConnectionState {
        self.client.get_connection_state().into()
    }

    /// Returns once the engine has registered this worker, or fails after
    /// `timeout_ms`.
    pub async fn wait_until_registered(&self, timeout_ms: u64) -> Result<(), IiiError> {
        // Clamped to a year: the SDK adds it to the current instant.
        let timeout = Duration::from_millis(timeout_ms.min(365 * 24 * 3_600_000));
        Ok(self.client.wait_until_registered(timeout).await?)
    }

    /// Disconnects for good. It returns once the connection is told to
    /// close, without waiting for it (so a handler may call it); a new
    /// worker under the same name may briefly meet the old one, which the
    /// engine then refuses with `WORKER_NAMESPACE_CONFLICT`.
    pub async fn shutdown(&self) {
        self.client.shutdown_async().await;
    }
}

impl Worker {
    async fn send(
        &self,
        function_id: String,
        payload: String,
        action: Option<CallAction>,
        options: CallOptions,
    ) -> Result<Value, IiiError> {
        let mut request = CallRequest::new(function_id, parse(&payload)?);
        request.action = action;
        request.timeout_ms = options.timeout_ms;
        let mut request = iii_sdk::CallRequestWithMetadata::from(request);
        if let Some(namespace) = options.namespace {
            request = request.namespace(namespace);
        }
        if let Some(metadata) = options.metadata {
            request = request.metadata(parse(&metadata)?);
        }
        let context = options
            .within
            .and_then(|invocation| invocation.context.clone());
        let parent = trace_parent(options.traceparent.as_deref(), context.as_ref())?;
        let call = self.client.call(request).with_context(parent);
        Ok(match context {
            Some(context) => iii_sdk::scope(context, call).await?,
            None => call.await?,
        })
    }
}

/// The trace a call belongs to: `traceparent`, else the invocation's.
///
/// The SDK reads it from the thread's OpenTelemetry context. A call from Swift
/// or Kotlin is polled on their threads, which do not have the handler's.
fn trace_parent(
    traceparent: Option<&str>,
    invocation: Option<&InvocationCtx>,
) -> Result<OtelContext, IiiError> {
    // Extraction starts from the thread's context: never another call's.
    let _root = OtelContext::new().attach();
    let parent = extract_context(
        traceparent.or_else(|| invocation?.traceparent.as_deref()),
        invocation.and_then(|invocation| invocation.baggage.as_deref()),
    );
    if traceparent.is_some_and(|value| {
        !has_traceparent_shape(value) || !parent.span().span_context().is_valid()
    }) {
        return Err(IiiError::Other {
            detail: "traceparent is not a valid W3C traceparent \
                     (00-<32 hex digits>-<16 hex digits>-<2 hex digits>): \
                     correct it, or leave it unset"
                .into(),
        });
    }
    Ok(parent)
}

/// Whether the fields of a `traceparent` have their W3C widths and digits.
/// OpenTelemetry's parser does not check the widths and accepts a leading
/// `+`: it reads `42` as a trace id padded with zeros, which is another trace.
fn has_traceparent_shape(value: &str) -> bool {
    let fields: Vec<&str> = value.split('-').collect();
    // Only a later version may add fields.
    fields.len() >= 4
        && (fields[0] != "00" || fields.len() == 4)
        && fields.iter().zip([2, 32, 16, 2]).all(|(field, width)| {
            field.len() == width
                && field
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    #[async_trait::async_trait]
    impl FunctionHandler for Echo {
        async fn handle(&self, invocation: Arc<Invocation>) -> Result<String, IiiError> {
            Ok(invocation.payload())
        }
    }

    fn worker() -> Worker {
        Worker {
            client: IIIClient::new("ws://127.0.0.1:0"),
            registered: Arc::default(),
        }
    }

    #[test]
    fn concurrent_registrations_have_one_winner_and_one_duplicate() {
        let worker = worker();
        let start = std::sync::Barrier::new(2);
        let register = || {
            let options = FunctionOptions {
                description: Some("x".repeat(512 * 1024)),
                ..Default::default()
            };
            start.wait();
            worker.register_function("example::echo".into(), options, Arc::new(Echo))
        };
        let results = std::thread::scope(|scope| {
            let other = scope.spawn(register);
            [register(), other.join().unwrap()]
        });
        let ([Ok(handle), Err(error)] | [Err(error), Ok(handle)]) = results else {
            panic!("expected one registration and one duplicate");
        };
        assert!(
            matches!(error, IiiError::Other { detail } if detail.contains("already registered"))
        );
        handle.unregister();
        worker
            .register_function(handle.id(), FunctionOptions::default(), Arc::new(Echo))
            .unwrap()
            .unregister();
    }

    #[test]
    fn rejected_registration_leaves_the_id_free_for_retry() {
        let worker = worker();
        let id = "example::echo";
        let handler: Arc<dyn FunctionHandler> = Arc::new(Echo);
        // Each NUL expands to six bytes in the 64 MiB JSON envelope.
        let oversized = FunctionOptions {
            description: Some("\0".repeat(12 * 1024 * 1024)),
            ..Default::default()
        };
        let rejected = worker.register_function(id.into(), oversized, handler.clone());
        assert!(rejected.is_err());
        let accepted = worker
            .register_function(id.into(), FunctionOptions::default(), handler)
            .unwrap();
        accepted.unregister();
    }
}
