mod channels;
pub mod context;
mod definitions;
mod dispatch;
pub mod engine;
pub mod error;
/// The shared generator of seeded random filters and documents, for the
/// differential tests of indexed matching.
#[cfg(test)]
#[path = "../../../../../crates/iii-filter/tests/support/gen.rs"]
mod filter_gen;
pub mod fx;
mod fx_env;
pub mod helpers;
pub mod hooks;
pub mod iii;
mod interface;
pub mod observable;
pub mod observe;
mod observer_set;
mod payload;
mod payload_function_ref;
mod process_marker;
pub mod protocol;
mod reporter;
pub mod stream_provider;
mod streams;
pub mod structs;
mod thread_safe;
mod transport;
pub mod types;

/// Public runtime/worker types. (Stage 1 submodule grouping.)
pub mod runtime {
    pub use crate::iii::{
        FunctionInfo, FunctionRef, IIIConnectionState, WorkerIdentityMode, WorkerInfo,
        WorkerMetadata,
    };
}

/// Public error types. (Stage 1 submodule grouping.)
pub mod errors {
    pub use crate::error::{Error, InvocationError};
}

// No `internal` submodule for Rust: the internal types grouped under
// `iii-sdk/internal` (Node) and `iii.internal` (Python) have no crate-root
// equivalent here. There is no `InternalHttpRequest` (the Rust SDK uses
// `iii_helpers::http::HttpRequest`), and the stream result types
// (`StreamSetResult`, `StreamUpdateResult`, `StreamDeleteResult`) live in `iii_helpers::stream`
// and are consumed inside `stream_provider.rs`, they are not re-exported at
// the crate root. Grouping them here would re-surface clean-break helpers
// types into the SDK, which the `compile_fail` doctests below deliberately
// forbid. Hence the `internal` grouping is a no-op for Rust.

/// Defines a function at module level, and [`register_worker`] registers it.
///
/// The function stays as written: other code calls it as a plain `fn`. The
/// attribute adds a definition beside it, collected before `main` runs. Each
/// client that [`register_worker`] makes registers every definition of the
/// process, before it connects, with the same `RegisterFunction` message as
/// [`IIIClient::register_function`].
///
/// ```rust,no_run
/// use iii_sdk::{Error, InitOptions, register_worker};
/// use schemars::JsonSchema;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Deserialize, JsonSchema)]
/// pub struct NewOrder {
///     sku: String,
///     qty: u32,
/// }
///
/// #[derive(Serialize, JsonSchema)]
/// pub struct Order {
///     id: String,
/// }
///
/// #[iii_sdk::function(function_id = "orders::create", description = "Create an order")]
/// pub async fn create(order: NewOrder) -> Result<Order, Error> {
///     Ok(Order { id: format!("{}-{}", order.sku, order.qty) })
/// }
///
/// let worker = register_worker("ws://localhost:49134", InitOptions::default());
/// // `orders::create` is registered on `worker`.
/// # worker.shutdown();
/// ```
///
/// # The function
///
/// A module-level `fn`, sync or `async`, in a form of
/// [`RegisterFunction::new`] and [`RegisterFunction::new_async`]: the request
/// as its argument, and the metadata (`Option<Value>`) as an optional second
/// one. It returns `Result<R, Error>`.
///
/// # The id
///
/// `function_id = "<worker>::<name>"` sets the id. Without it, the id is the
/// worker's name, `::`, and the function's name as written: `create` in the
/// `orders` worker is `orders::create`. The worker's name is the top-level
/// `name` of the nearest `iii.worker.yaml` at or above the crate's folder
/// (`CARGO_MANIFEST_DIR`), read when the crate compiles. Cargo compiles the
/// crate again when that file changes. `III_WORKER_NAME` does not change ids.
///
/// Cargo does not compile the crate again when a nearer `iii.worker.yaml` is
/// added later: stable Rust cannot track a file that does not exist, so an
/// incremental build keeps the ids of the manifest above it. After you add a
/// nearer manifest, set `function_id`, change a source file of the crate, or
/// run `cargo clean`.
///
/// The inferred id must match the pattern of a function id: two parts or
/// more of ASCII letters, digits, `_` and `-`, joined by `::`. `function_id`
/// is required, and its absence is a compile error, when no manifest is
/// found, the manifest has no top-level `name`, or the inferred id does not
/// match the pattern (a worker name with a `.`, for example). An id set with
/// `function_id` is taken as the registration call takes it: any id that is
/// not empty.
///
/// # Options
///
/// The options of the registration call, by the names of the
/// [`RegisterFunction`] methods:
///
/// | Option | Value | Same as |
/// | --- | --- | --- |
/// | `function_id` | string literal | the id of [`IIIClient::register_function`] |
/// | `description` | `impl Into<String>` | [`RegisterFunction::description`] |
/// | `metadata` | `Value` | [`RegisterFunction::metadata`] |
/// | `request_format` | `Value` | [`RegisterFunction::request_format`] |
/// | `response_format` | `Value` | [`RegisterFunction::response_format`] |
/// | `args_format` | a type | [`RegisterFunction::args_format`] |
/// | `args_format_value` | `Value` | [`RegisterFunction::args_format_value`] |
/// | `private` | none, or `bool` | [`RegisterFunction::private`] |
/// | `observable` | `bool` | [`RegisterFunction::observable`] |
/// | `local_dispatch` | `bool` | [`RegisterFunction::local_dispatch`] |
/// | `trace_payloads` | `bool` | [`RegisterFunction::trace_payloads`] |
/// | `trace_payloads_when` | `Fn(&Value) -> bool` | [`RegisterFunction::trace_payloads_when`] |
/// | `trace_error_details` | `bool` | [`RegisterFunction::trace_error_details`] |
///
/// The values other than `function_id` are expressions, evaluated each time
/// a client registers the function. `trace_payloads` and
/// `trace_payloads_when` together are a compile error.
///
/// # Schemas
///
/// The request and response schemas come from the first of: the options,
/// the handler's types (as [`RegisterFunction::new`] derives them), and the
/// `request` and `response` of the function's entry in `interface.json`.
///
/// # A duplicate id
///
/// Two definitions with one id, or a definition and a registration call with
/// its id, panic as two registration calls with one id do.
pub use iii_sdk_macros::function;

/// Items of the expansion of [`function`]. Not public API.
#[doc(hidden)]
pub mod __private {
    pub use crate::definitions::{FunctionDefinition, private};
    pub use inventory;
}

pub use context::{InvocationCtx, current_client, current_invocation, scope};
pub use error::{Error, InvocationError};
pub use hooks::{AddedHook, Call, DeliverHook, Keys, Match, RemovedHook};
pub use iii::TelemetryOptions;
pub use iii::{IIIClient, ObserveSupportListener, RegisterFunction, WorkerIdentityMode};
pub use iii_filter::{Doc, Filter};
pub use iii_helpers::queue::EnqueueResult;
pub use observable::{ObserveRejection, Observer};
pub use observe::{
    Observed, ObservedError, ObserverHandle, ObserverOptions, ObserverReason, ObserverStatus,
    Source, StateListener, Target,
};
pub use payload_function_ref::PayloadFunctionRef;
#[allow(deprecated)]
pub use protocol::TriggerAction;
pub use protocol::{
    Activation, CallAction, CallRequest, CallRequestWithMetadata, Caller, Capture, Dispatch,
    InvocationStatus, Message, ObserverState, ParentCaller, capture_fires,
};
#[allow(deprecated)]
pub use stream_provider::IStream;
pub use streams::{InputStream, OutputStream, Pipe, StreamInfo};
pub use structs::MiddlewareFunctionInput;
pub use types::{StreamRequest, StreamResponse};

/// Configuration options passed to [`register_worker`].
///
/// # Examples
/// ```rust,no_run
/// use iii_sdk::{register_worker, InitOptions};
///
/// let worker = register_worker("ws://localhost:49134", InitOptions::default());
/// ```
#[derive(Debug, Clone, Default)]
pub struct InitOptions {
    /// Custom worker metadata. Auto-detected if `None`. In managed identity
    /// mode, process-wide identity variables override matching fields.
    pub metadata: Option<iii::WorkerMetadata>,
    /// Custom HTTP headers sent during the WebSocket handshake, on the main
    /// connection and on the sockets of the streams bound to this client.
    /// `Authorization: Bearer $III_TOKEN` is added unless you set
    /// `Authorization` here.
    pub headers: Option<std::collections::HashMap<String, String>>,
    /// OpenTelemetry configuration.
    pub otel: Option<iii_helpers::observability::OtelConfig>,
    /// Namespace this worker belongs to. In managed mode, resolution order is
    /// `namespace` > env `III_NAMESPACE` > `None`. In explicit mode, the
    /// environment is not used.
    ///
    /// It scopes more than the registration. The worker and its functions
    /// register here, and everything the worker does afterwards follows it: a
    /// [`IIIClient::call`] resolves its target here and an
    /// [`IIIClient::observe`] its source and target, unless they name
    /// another namespace.
    pub namespace: Option<String>,
    /// Selects whether process-wide managed identity variables can override
    /// this connection's metadata. Auxiliary connections should use
    /// [`WorkerIdentityMode::Explicit`].
    pub identity: WorkerIdentityMode,
    /// A JSON object containing only a nonempty `tiers` array. Each tier has
    /// `name`, `grade`, `effects`, and optional `unknown`.
    /// If `III_FX` also supplies tiers, those take precedence after both
    /// sources are validated. A ceiling can only come from `III_FX`.
    pub fx: Option<serde_json::Value>,
}

/// Engine address used when neither an explicit address nor `III_URL` is set.
///
/// The IPv4 loopback is spelled out on purpose: `localhost` can resolve to
/// `::1` on a host whose engine only listens on IPv4.
pub const DEFAULT_ENGINE_URL: &str = "ws://127.0.0.1:49134";

/// Resolves the engine address from the environment: `III_URL`, else
/// [`DEFAULT_ENGINE_URL`].
pub fn engine_url_from_env() -> String {
    std::env::var("III_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ENGINE_URL.to_string())
}

/// Register the worker using the engine address from the environment.
///
/// The supervisor that spawned this process — `iii compose`, a container
/// runtime, systemd — sets `III_URL`, the same way it sets `III_NAMESPACE` and
/// `III_WORKER_NAME`. Rust has no default arguments, so this is the zero-address
/// form; [`register_worker`] with an explicit address is unchanged.
///
/// # Examples
/// ```rust,no_run
/// use iii_sdk::{register_worker_from_env, InitOptions};
///
/// // III_URL when set, ws://127.0.0.1:49134 otherwise.
/// let worker = register_worker_from_env(InitOptions::default());
/// worker.shutdown();
/// ```
pub fn register_worker_from_env(options: InitOptions) -> IIIClient {
    register_worker(&engine_url_from_env(), options)
}

/// Register the worker with a iii instance, returns a connected worker client.
/// The WebSocket connection is established automatically in a dedicated
/// background thread with its own tokio runtime.
///
/// Call [`IIIClient::shutdown`] before the end of `main` to cleanly stop the
/// connection and join the background thread. In Rust the process exits
/// when `main` returns, terminating all threads, so `shutdown()` must be
/// called while `main` is still running.
///
/// This call reads `III_FX` once, treating an unset or empty value as absent.
/// A configured value must be a JSON object with `ceiling`, `tiers`, or both.
/// A ceiling must be `unknown`, `self-declared`, `declared`, or `confirmed`.
/// Both sources are validated before connecting. The worker sends the environment
/// ceiling and uses environment tiers over [`InitOptions::fx`] tiers, warning
/// once per client if both supply tiers.
///
/// # Arguments
/// * `address` - WebSocket URL of the III engine (e.g. `ws://localhost:49134`).
/// * `options` - Configuration for the worker, including metadata, telemetry, and FX tiers.
///
/// # Examples
/// ```rust,no_run
/// use iii_sdk::{register_worker, InitOptions};
///
/// let worker = register_worker("ws://localhost:49134", InitOptions::default());
/// // register functions, handle events, etc.
/// worker.shutdown(); // cleanly stops the connection thread
/// ```
///
/// # Panics
///
/// When `III_FX` or [`InitOptions::fx`] is invalid.
pub fn register_worker(address: &str, options: InitOptions) -> IIIClient {
    let InitOptions {
        metadata,
        headers,
        otel,
        namespace,
        identity,
        fx,
    } = options;

    let iii = IIIClient::with_identity(address, metadata.unwrap_or_default(), identity, fx);

    match identity {
        WorkerIdentityMode::Managed => {
            // options.namespace > III_NAMESPACE > None (engine applies its default).
            if let Some(ns) = iii::resolve_namespace(namespace) {
                iii.set_namespace(ns);
            }
        }
        WorkerIdentityMode::Explicit => {
            if let Some(ns) = namespace {
                iii.set_namespace(ns);
            }
        }
    }

    if let Some(h) = headers {
        iii.set_headers(h);
    }

    if let Some(cfg) = otel {
        iii.set_otel_config(cfg);
    }

    // The functions of `#[iii_sdk::function]`, in the first registrations.
    definitions::register_all(&iii);

    iii.connect();

    iii
}

// ---------------------------------------------------------------------------
// Compile-fail doctests: these enforce that the four low-level channel items
// (now under `protocol`) are NOT reachable at the crate root. They live here
// (not in `tests/`) because `cargo test --doc` only picks up doctests inside
// `src/`.
// ---------------------------------------------------------------------------

/// ```compile_fail
/// use iii_sdk::ChannelDirection;
/// ```
#[allow(dead_code)]
fn _ensure_channel_direction_not_top_level() {}

/// ```compile_fail
/// use iii_sdk::ChannelItem;
/// ```
#[allow(dead_code)]
fn _ensure_channel_item_not_top_level() {}

/// ```compile_fail
/// use iii_sdk::extract_channel_refs;
/// ```
#[allow(dead_code)]
fn _ensure_extract_channel_refs_not_top_level() {}

/// ```compile_fail
/// use iii_sdk::is_channel_ref;
/// ```
#[allow(dead_code)]
fn _ensure_is_channel_ref_not_top_level() {}

// ---------------------------------------------------------------------------
// Compile-fail doctest: enforces that `create_channel` (relocated to
// `helpers`) is no longer callable on `IIIClient`.
// ---------------------------------------------------------------------------

/// ```compile_fail
/// let iii = iii_sdk::IIIClient::new("ws://x");
/// iii.create_channel(None);
/// ```
#[allow(dead_code)]
fn _ensure_create_channel_not_on_instance() {}

// ---------------------------------------------------------------------------
// Stage 1 runtime submodule: runtime/worker types are reachable at their new
// canonical path `iii_sdk::runtime`.
// ---------------------------------------------------------------------------

/// ```rust,no_run
/// use iii_sdk::runtime::{
///     FunctionInfo, FunctionRef, IIIConnectionState, WorkerInfo, WorkerMetadata,
/// };
/// ```
#[allow(dead_code)]
fn _ensure_runtime_submodule_path() {}

/// ```compile_fail
/// use iii_sdk::IIIConnectionState;
/// ```
#[allow(dead_code)]
fn _ensure_connection_state_not_top_level() {}

// ---------------------------------------------------------------------------
// Call-native streams (0.27): `InputStream`, `OutputStream`, `StreamInfo` and
// `Pipe` are at the crate root; the low-level wire items are under
// `protocol`; the channel API is gone.
// ---------------------------------------------------------------------------

/// ```rust,no_run
/// use iii_sdk::{InputStream, OutputStream, Pipe, StreamInfo};
/// use iii_sdk::protocol::{
///     ChannelDirection, ChannelItem, StreamChannelRef, extract_channel_refs, is_channel_ref,
/// };
/// # async fn demo(iii: &iii_sdk::IIIClient) -> Result<(), iii_sdk::Error> {
/// let Pipe { input, output } = iii.pipe().await?;
/// # Ok(()) }
/// ```
#[allow(dead_code)]
fn _ensure_stream_types_paths() {}

/// ```compile_fail
/// use iii_sdk::channel::{ChannelReader, ChannelWriter};
/// ```
#[allow(dead_code)]
fn _ensure_channel_submodule_removed() {}

/// ```compile_fail
/// use iii_sdk::channels::StreamChannelRef;
/// ```
#[allow(dead_code)]
fn _ensure_channels_module_private() {}

/// ```compile_fail
/// use iii_sdk::helpers::create_channel;
/// ```
#[allow(dead_code)]
fn _ensure_create_channel_removed() {}

/// ```compile_fail
/// use iii_sdk::helpers::{ChannelDirection, extract_channel_refs};
/// ```
#[allow(dead_code)]
fn _ensure_channel_helpers_moved_to_protocol() {}

// ---------------------------------------------------------------------------
// Stage 1 errors submodule: the renamed error type is reachable at its new
// canonical path `iii_sdk::errors::Error`.
// ---------------------------------------------------------------------------

/// ```rust,no_run
/// use iii_sdk::errors::Error;
/// fn _takes(_e: Error) {}
/// ```
#[allow(dead_code)]
fn _ensure_errors_submodule_path() {}

// ---------------------------------------------------------------------------
// 0.20 clean break: the deprecated crate-root re-exports and renamed aliases
// are removed. The relocated types live under their canonical submodule paths
// (`iii_sdk::runtime`) and the renamed types use their new names
// (`IIIClient`, `Error`, `TelemetryOptions`).
// ---------------------------------------------------------------------------

/// ```compile_fail
/// use iii_sdk::{Channel, ChannelReader, ChannelWriter, StreamChannelRef};
/// ```
#[allow(dead_code)]
fn _ensure_channel_types_not_top_level() {}

/// ```compile_fail
/// use iii_sdk::{FunctionInfo, FunctionRef, WorkerInfo, WorkerMetadata};
/// ```
#[allow(dead_code)]
fn _ensure_runtime_types_not_top_level() {}

/// ```compile_fail
/// use iii_sdk::III;
/// ```
#[allow(dead_code)]
fn _ensure_renamed_client_alias_removed() {}

/// ```compile_fail
/// use iii_sdk::IIIError;
/// ```
#[allow(dead_code)]
fn _ensure_renamed_error_alias_removed() {}

/// ```compile_fail
/// use iii_sdk::WorkerTelemetryMeta;
/// ```
#[allow(dead_code)]
fn _ensure_renamed_telemetry_alias_removed() {}

// ---------------------------------------------------------------------------
// Stream types relocated to `iii_helpers::stream`: they are no longer reachable
// at the crate root, and are reachable from the helpers submodule.
// ---------------------------------------------------------------------------

/// ```compile_fail
/// use iii_sdk::{StreamChangeEvent, StreamJoinLeaveEvent};
/// ```
#[allow(dead_code)]
fn _ensure_stream_events_not_top_level() {}

/// ```compile_fail
/// use iii_sdk::{UpdateOp, StreamGetInput};
/// ```
#[allow(dead_code)]
fn _ensure_stream_io_types_not_top_level() {}

/// ```rust,no_run
/// # #![allow(deprecated)]
/// use iii_helpers::stream::{StreamChangeEvent, StreamJoinLeaveEvent};
/// fn _takes(_a: StreamChangeEvent, _b: StreamJoinLeaveEvent) {}
/// ```
#[allow(dead_code)]
fn _ensure_stream_events_helpers_path() {}

// ---------------------------------------------------------------------------
// engine submodule grouping: engine constants and the remote handler type are
// reachable only at their canonical path `iii_sdk::engine`. Rust folds this
// grouping into the existing `engine` module (the file `engine.rs`) rather than
// a separate `pub mod engine { ... }` block, which would clash with it.
// ---------------------------------------------------------------------------

/// ```rust,no_run
/// use iii_sdk::engine::{EngineFunctions, EngineSources, RemoteFunctionHandler};
/// let _ = (EngineFunctions::LIST_FUNCTIONS, EngineSources::LOG);
/// fn _takes(_h: RemoteFunctionHandler) {}
/// ```
#[allow(dead_code)]
fn _ensure_engine_submodule_path() {}

/// ```compile_fail
/// use iii_sdk::{EngineFunctions, EngineSources};
/// ```
#[allow(dead_code)]
fn _ensure_engine_constants_not_top_level() {}

/// ```rust,no_run
/// use iii_sdk::errors::InvocationError;
/// fn _takes(_e: InvocationError) {}
/// ```
#[allow(dead_code)]
fn _ensure_invocation_error_path() {}

/// ```rust,no_run
/// use iii_sdk::{StreamRequest, StreamResponse};
/// fn _takes(_req: StreamRequest, _res: StreamResponse) {}
/// ```
#[allow(dead_code)]
fn _ensure_stream_request_response_path() {}

// ---------------------------------------------------------------------------
// protocol submodule grouping: the low-level protocol message and
// register-input types are reachable only at their canonical path
// `iii_sdk::protocol` and are no longer re-exported at the crate root.
// ---------------------------------------------------------------------------

/// ```rust,no_run
/// # #![allow(deprecated)]
/// use iii_sdk::protocol::{
///     CallRequest, CallRequestWithMetadata, ErrorBody, FunctionMessage, RegisterFunctionMessage,
///     TriggerRequest, TriggerRequestWithMetadata,
/// };
/// ```
#[allow(dead_code)]
fn _ensure_protocol_submodule_path() {}

/// ```compile_fail
/// use iii_sdk::{ErrorBody, FunctionMessage, RegisterFunctionMessage};
/// ```
#[allow(dead_code)]
fn _ensure_protocol_types_not_top_level() {}

/// ```compile_fail
/// use iii_sdk::TriggerRequest;
/// ```
#[allow(dead_code)]
fn _ensure_trigger_request_not_top_level() {}

// ---------------------------------------------------------------------------
// EnqueueResult is re-exported at the crate root for convenience alongside
// `CallAction`, mirroring its canonical home in `iii_helpers::queue`.
// ---------------------------------------------------------------------------

/// ```rust,no_run
/// use iii_sdk::EnqueueResult;
/// ```
#[allow(dead_code)]
fn _ensure_enqueue_result_at_root() {}

// ---------------------------------------------------------------------------
// observe: the call, observer and hook APIs are reachable at the crate root.
// ---------------------------------------------------------------------------

/// ```rust,no_run
/// # #![allow(deprecated)]
/// use iii_sdk::{
///     AddedHook, Call, CallAction, CallRequest, Caller, Capture, DeliverHook, Dispatch,
///     Doc, Filter, InvocationCtx, Keys, Match, ObserveRejection, Observed, Observer,
///     ObserverHandle, ObserverOptions, ObserverState, RemovedHook, Source, Target,
///     TriggerAction, current_invocation, scope,
/// };
/// use iii_sdk::protocol::observe_codes::UNSUPPORTED;
/// let _ = (Source::function("a::b"), ObserverOptions::default(), Target::function("c::d"));
/// ```
#[allow(dead_code)]
fn _ensure_observe_root_paths() {}

/// ```compile_fail
/// use iii_sdk::{Observe, ObserveHandler};
/// ```
#[allow(dead_code)]
fn _ensure_owner_delivery_api_removed() {}

/// ```compile_fail
/// let iii = iii_sdk::IIIClient::new("ws://x");
/// let _ = iii.register_trigger(todo!());
/// ```
#[allow(dead_code, unreachable_code)]
fn _ensure_register_trigger_removed() {}

/// ```rust,no_run
/// # #![allow(deprecated)]
/// # async fn demo(iii: &iii_sdk::IIIClient) -> Result<(), iii_sdk::Error> {
/// use iii_sdk::protocol::{TriggerAction, TriggerRequest, TriggerRequestWithMetadata};
/// iii.trigger(TriggerRequest::new("orders::create", serde_json::json!({}))).await?;
/// let request: TriggerRequestWithMetadata = TriggerRequest {
///     function_id: "audit::log".into(),
///     payload: serde_json::json!({}),
///     action: Some(TriggerAction::Void),
///     timeout_ms: None,
/// }
/// .into();
/// iii.trigger(request.metadata(serde_json::json!({ "tenant": "acme" }))).await?;
/// # Ok(()) }
/// ```
#[allow(dead_code)]
fn _ensure_the_trigger_alias_compiles() {}
