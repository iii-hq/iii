use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::{
    error::Error, observable::FunctionEntry, payload::PayloadHandler,
    protocol::RegisterFunctionMessage,
};

/// A dispatchable function handler. Receives the invocation payload.
///
/// Handlers that also want the optional per-invocation `metadata` sidecar use
/// [`RemoteFunctionHandlerWithMetadata`]; this single-argument shape is kept
/// for backward compatibility.
pub type RemoteFunctionHandler =
    Arc<dyn Fn(Value) -> BoxFuture<'static, Result<Value, Error>> + Send + Sync>;

/// A dispatchable function handler that also receives the optional
/// per-invocation `metadata` sidecar (delivered as a distinct argument
/// alongside the payload; `None` when the caller attached none).
///
/// Kept for backward compatibility: the SDK dispatches to handlers that also
/// take the payload as JSON text.
/// <!-- docs:internal -->
pub type RemoteFunctionHandlerWithMetadata =
    Arc<dyn Fn(Value, Option<Value>) -> BoxFuture<'static, Result<Value, Error>> + Send + Sync>;

/// Which calls' payloads are recorded on the call's span, when not all.
#[derive(Clone)]
pub(crate) enum TracePayloads {
    /// See [`RegisterFunction::trace_payloads`](crate::RegisterFunction::trace_payloads).
    Never,
    /// Those of the inputs it returns `true` for: see
    /// [`RegisterFunction::trace_payloads_when`](crate::RegisterFunction::trace_payloads_when).
    When(Arc<dyn Fn(&Value) -> bool + Send + Sync>),
}

#[derive(Clone)]
pub struct RemoteFunctionData {
    pub message: RegisterFunctionMessage,
    pub(crate) handler: Option<PayloadHandler>,
    /// Observe state: observers, deliver hook, local dispatch.
    pub(crate) observe: Arc<FunctionEntry>,
}

/// Incoming streaming request received by a function that serves HTTP.
///
/// Alias of [`iii_helpers::http::HttpRequest`].
pub type StreamRequest<T = Value> = iii_helpers::http::HttpRequest<T>;

/// Streaming response type, mirroring the Node and Python `StreamResponse`.
///
/// Alias of [`iii_helpers::http::HttpResponse`]; added for cross-language parity.
pub type StreamResponse<T = Value> = iii_helpers::http::HttpResponse<T>;

#[cfg(test)]
mod tests {
    #[test]
    fn http_request_defaults_when_missing_fields() {
        let request: iii_helpers::http::HttpRequest = serde_json::from_str("{}").unwrap();

        assert!(request.query_params.is_empty());
        assert!(request.path_params.is_empty());
        assert!(request.headers.is_empty());
        assert_eq!(request.path, "");
        assert_eq!(request.method, "");
        assert!(request.body.is_null());
    }
}
