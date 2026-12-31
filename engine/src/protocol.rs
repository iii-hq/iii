// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::{collections::HashMap, fmt, sync::Arc};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use uuid::Uuid;

use crate::invocation::{auth::HttpAuthConfig, method::HttpMethod};

/// Namespace used when a message carries no explicit `namespace`.
pub use iii_engine_base::DEFAULT_NAMESPACE;

/// Returns the effective namespace for an optional wire-level namespace,
/// falling back to [`DEFAULT_NAMESPACE`] when absent.
pub fn effective_namespace(ns: &Option<String>) -> &str {
    ns.as_deref().unwrap_or(DEFAULT_NAMESPACE)
}

/// [`DEFAULT_NAMESPACE`] as an owned `String`. Used as a `#[serde(default)]`
/// for owned namespace fields so payloads that predate the field decode to
/// `default` rather than failing.
pub fn default_namespace() -> String {
    DEFAULT_NAMESPACE.to_string()
}

/// [`Message::RegistrationRejected`] code: another live worker already runs
/// under this name in this namespace.
///
/// Defined, but **not emitted yet** — deferred to Task 9.5, after the SDKs learn
/// to handle `RegistrationRejected`. Rejecting a worker means closing its
/// connection, and today's SDKs would simply reconnect and be rejected again,
/// forever. See `.superpowers/sdd/task-4-report.md` for the `hostname:pid`
/// naming problem this code has to solve before it can ship.
pub const WORKER_NAMESPACE_CONFLICT: &str = "WORKER_NAMESPACE_CONFLICT";

/// [`Message::RegistrationRejected`] code: another live worker in this
/// namespace already exports this function id. Only that one registration is
/// refused; the connection stays open.
pub const FUNCTION_NAMESPACE_CONFLICT: &str = "FUNCTION_NAMESPACE_CONFLICT";

/// [`Message::RegistrationRejected`] code: the worker declared a namespace its
/// session is not scoped to. Fatal: the engine closes the connection. SDKs
/// announce themselves with a fire-and-forget `engine::workers::register`, so
/// an invocation error alone would go unread and leave the worker serving from
/// `default`.
pub const NAMESPACE_FORBIDDEN: &str = "NAMESPACE_FORBIDDEN";

/// A namespace field was present and held nothing but whitespace.
pub const INVALID_NAMESPACE: &str = "INVALID_NAMESPACE";

/// Whether a namespace field was named and left empty.
///
/// Absent and blank are opposite intents. Absent asks for [`DEFAULT_NAMESPACE`];
/// blank names a namespace and gives nothing to name it with. Reading blank as
/// absent puts the worker in `default` — somewhere it never asked for, where
/// every call and observer it makes then follows it, and the one place an
/// operator cannot see by reading the declaration. Filing it under the empty
/// string is worse still: a namespace nobody can address or type.
///
/// The SDKs refuse this at construction, each in its own way. The engine
/// refuses it again because it is the only party every client goes through, and
/// because an SDK that forgets (or a hand-rolled client) must not be able to
/// create a namespace with no name.
pub fn is_blank_namespace(ns: &Option<String>) -> bool {
    ns.as_deref().is_some_and(|ns| ns.trim().is_empty())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpInvocationRef {
    pub url: String,
    #[serde(default = "default_http_method")]
    pub method: HttpMethod,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub auth: Option<HttpAuthConfig>,
}

fn default_http_method() -> HttpMethod {
    HttpMethod::Post
}

/// How a caller wants an `InvokeFunction` handled: queued (`enqueue`) or
/// fire-and-forget (`void`). Absent means request/response.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum CallAction {
    Enqueue { queue: String },
    Void,
}

/// Reads an optional field leniently: `null` or a value that does not decode
/// as `T` reads as absent (logged at debug) instead of failing the whole
/// message. For the fields observe adds to existing messages, where a peer
/// getting one wrong must not lose the call it rides on.
pub(crate) fn deserialize_lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(None);
    }
    match serde_json::from_value(value) {
        Ok(decoded) => Ok(Some(decoded)),
        Err(err) => {
            tracing::debug!(error = %err, "ignoring a malformed optional field");
            Ok(None)
        }
    }
}

/// Reads `null` as the field's default, like an absent field: the observe
/// fixtures' rule that every optional field also accepts `null`.
fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Option::unwrap_or_default)
}

/// Reads `observe.agent`: `null` is absent, an empty `id` is no `id`, and a
/// value that is not an object fails (serde also reads a struct from an array).
fn deserialize_agent<'de, D>(deserializer: D) -> Result<Option<ObserverAgent>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(agent) = Option::<serde_json::Map<String, Value>>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let mut agent: ObserverAgent =
        serde_json::from_value(Value::Object(agent)).map_err(serde::de::Error::custom)?;
    agent.id = agent.id.filter(|id| !id.is_empty());
    Ok(Some(agent))
}

/// Deserialize a present field as `Some(value)` even when the value is `null`.
/// Pair with `#[serde(default)]` so an absent field still reads as `None`.
fn deserialize_present<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// [`deserialize_present`] for a payload kept as its JSON text.
fn deserialize_present_raw<'de, D>(deserializer: D) -> Result<Option<RawJson>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    RawJson::deserialize(deserializer).map(Some)
}

/// Reads `null` as `true`, like an absent field defaulting to `true`.
fn deserialize_null_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<bool>::deserialize(deserializer).map(|flag| flag.unwrap_or(true))
}

/// Reads `invocationresult.matched` leniently, so a malformed list never
/// costs the caller its result: `null` is absent (the host did not narrow
/// the call's observers), an array is its string ids (any other element is
/// skipped), and any other value is an empty list (the host narrowed them to
/// none).
fn deserialize_matched<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::Null => None,
        Value::Array(ids) => Some(
            ids.into_iter()
                .filter_map(|id| match id {
                    Value::String(id) => Some(id),
                    _ => None,
                })
                .collect(),
        ),
        _ => Some(Vec::new()),
    })
}

/// Reads a flag that only `true` sets: `null` and any other value read as
/// `false`, like an absent field.
fn deserialize_only_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(matches!(
        Value::deserialize(deserializer)?,
        Value::Bool(true)
    ))
}

fn default_true() -> bool {
    true
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

fn is_true(flag: &bool) -> bool {
    *flag
}

/// Only an absent field means no publication. Do not normalize alternative UUID
/// spellings or include a rejected identity in a diagnostic.
fn deserialize_publication_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Uuid>, D::Error> {
    struct CanonicalUuid;
    impl serde::de::Visitor<'_> for CanonicalUuid {
        type Value = Uuid;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a canonical publication UUID")
        }

        fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Uuid, E> {
            Uuid::try_parse(text)
                .ok()
                .filter(|id| id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == text)
                .ok_or_else(|| E::custom("invalid publication_id"))
        }
    }
    deserializer
        .deserialize_str(CanonicalUuid)
        .map(Some)
        .map_err(|_| serde::de::Error::custom("invalid publication_id"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Message {
    RegisterFunction {
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_format: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_format: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        metadata: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        invocation: Option<HttpInvocationRef>,
        /// JSON Schema the engine validates observers' `args` against. A
        /// function without one takes no args.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args_format: Option<Value>,
        /// Only the connection that hosts the function may invoke it; anyone
        /// may observe it, and it is never an observer's target.
        #[serde(
            default,
            deserialize_with = "deserialize_null_default",
            skip_serializing_if = "is_false"
        )]
        private: bool,
        /// `false`: every `observe` of the function fails with
        /// `NOT_OBSERVABLE`.
        #[serde(
            default = "default_true",
            deserialize_with = "deserialize_null_true",
            skip_serializing_if = "is_true"
        )]
        observable: bool,
        /// The 0.25 `observe` object, which 0.25 SDKs send and v2 SDKs never
        /// do. Boxed like `Observe.source`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observe: Option<Box<ObserveDescriptor>>,
        /// What the function does outside its process (iii fx): its
        /// `{list, grade, laws}` from the worker's `interface.json`. Raw JSON
        /// here, so that a malformed value costs the function its effects,
        /// not its registration (see [`crate::fx::FunctionEffects::parse`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effects: Option<Value>,
        #[serde(
            default,
            deserialize_with = "deserialize_publication_id",
            skip_serializing_if = "Option::is_none"
        )]
        publication_id: Option<Uuid>,
    },
    UnregisterFunction {
        id: String,
    },
    InvokeFunction {
        /// Opaque reference for a negotiated restricted delivery; never a policy from the SDK.
        #[serde(
            default,
            deserialize_with = "crate::fx::context::FxReference::present",
            skip_serializing_if = "Option::is_none"
        )]
        fx_context: Option<crate::fx::context::FxReference>,
        /// Absent on a fire-and-forget (`void`) call. The engine always sends
        /// one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation_id: Option<Uuid>,
        function_id: String,
        data: Value,
        /// W3C trace-context traceparent header for distributed tracing
        #[serde(skip_serializing_if = "Option::is_none")]
        traceparent: Option<String>,
        /// W3C baggage header for cross-cutting context propagation
        #[serde(skip_serializing_if = "Option::is_none")]
        baggage: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        action: Option<CallAction>,
        /// Per-invocation metadata sidecar, delivered to the target handler as a
        /// distinct argument (not folded into `data`). Optional and additive:
        /// omitted when absent, so older peers that don't send/expect it stay
        /// wire-compatible.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<std::sync::Arc<Value>>,
        /// Target namespace for routing. Optional and additive: absent means
        /// [`DEFAULT_NAMESPACE`], so older peers that don't send it stay
        /// wire-compatible.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        /// Who made the call (protocol.md §2.4). Worker→engine: the handler
        /// the call was made from, asserted by the SDK. Engine→worker: also
        /// `worker_id` / `worker_name`, stamped from the calling connection.
        /// Boxed so the variant stays small on the hot path.
        ///
        /// The three observe fields are read leniently: a malformed value is
        /// treated as absent rather than failing the whole call.
        #[serde(
            default,
            deserialize_with = "deserialize_lenient",
            skip_serializing_if = "Option::is_none"
        )]
        caller: Option<Box<Caller>>,
        /// Depth of the causal chain in observe hops. Absent means 0.
        #[serde(
            default,
            deserialize_with = "deserialize_lenient",
            skip_serializing_if = "Option::is_none"
        )]
        observe_depth: Option<u32>,
        /// Engine→worker: present on every observer activation and on every
        /// call through an observer. Worker→engine: a call through the
        /// observer `observer_id` (`iii.call({ observer, payload })`).
        #[serde(
            default,
            deserialize_with = "deserialize_lenient",
            skip_serializing_if = "Option::is_none"
        )]
        activation: Option<Activation>,
        #[serde(
            default,
            deserialize_with = "deserialize_publication_id",
            skip_serializing_if = "Option::is_none"
        )]
        publication_id: Option<Uuid>,
    },
    InvocationResult {
        invocation_id: Uuid,
        function_id: String,
        /// The executor's return value. `"result": null` (returned null) and
        /// an absent field (returned nothing) are different answers, and the
        /// caller distinguishes them: `state::get` on a miss is `null`.
        #[serde(
            default,
            deserialize_with = "deserialize_present",
            skip_serializing_if = "Option::is_none"
        )]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<ErrorBody>,
        /// W3C trace-context traceparent header for distributed tracing
        #[serde(skip_serializing_if = "Option::is_none")]
        traceparent: Option<String>,
        /// W3C baggage header for cross-cutting context propagation
        #[serde(skip_serializing_if = "Option::is_none")]
        baggage: Option<String>,
        /// Host→engine: the observers the function's match hook matched for
        /// this routed call (v2 §8.2, decision 55). The engine delivers it to
        /// those of them that are active observers of the function and whose
        /// `on` and filters match it. Absent when the host did not narrow the
        /// call's observers (the function has no match hook): the engine then
        /// evaluates every active observer of the function. Read from a
        /// connection that declared `observe.v2` only, and leniently
        /// (`null` is absent; a malformed list is empty). The engine never
        /// forwards it.
        #[serde(
            default,
            deserialize_with = "deserialize_matched",
            skip_serializing_if = "Option::is_none"
        )]
        matched: Option<Vec<String>>,
        /// Host→engine: the function's deliver hook delivered this routed
        /// call, and the engine delivers it to no observer (decision 55).
        /// Sent only as `true`, which outweighs `matched`. Read from a
        /// connection that declared `observe.v2` only; anything but `true`
        /// reads as `false`. The engine never forwards it.
        #[serde(
            default,
            deserialize_with = "deserialize_only_true",
            skip_serializing_if = "is_false"
        )]
        delivered: bool,
    },
    RegisterService {
        id: String,
        #[serde(default)]
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_service_id: Option<String>,
    },
    Ping,
    Pong,
    /// Worker→engine, sent as the first message of a reconnect, before the
    /// registration replay: `previous_worker_id` and `reattach_token` are
    /// the values the engine handed this worker via `WorkerRegistered` on
    /// its previous connection. The engine retires that previous connection
    /// (same teardown as a disconnect) so the replay lands on a clean slate
    /// instead of racing the old connection's cleanup. The token is
    /// required: worker ids are publicly discoverable, the token was only
    /// ever sent over the previous connection's own socket. Old engines
    /// warn-log and ignore unknown message types, so this is version-skew
    /// safe.
    Reattach {
        previous_worker_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reattach_token: Option<String>,
    },
    WorkerRegistered {
        worker_id: String,
        /// Secret the worker must present in `Reattach` to retire this
        /// connection after a reconnect. Optional on the wire so older
        /// SDKs/engines interop cleanly.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reattach_token: Option<String>,
        /// Protocol features this engine supports ([`ENGINE_FEATURES`]).
        /// Absent from engines older than 0.25.
        #[serde(
            default,
            deserialize_with = "deserialize_features",
            skip_serializing_if = "Vec::is_empty"
        )]
        features: Vec<String>,
    },
    RegistrationRejected {
        code: String,
        namespace: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worker_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        function_id: Option<String>,
        owner_worker_id: String,
        #[serde(
            default,
            deserialize_with = "deserialize_publication_id",
            skip_serializing_if = "Option::is_none"
        )]
        publication_id: Option<Uuid>,
    },

    // ── observe (protocol.md §2). Sent by the engine only to connections that
    // declared `observe.v1`; decoded from anyone. ──
    /// Observing worker → engine: create, or idempotently replay, an observer
    /// owned by the sending connection.
    Observe {
        /// Client-generated, stable across replays.
        id: String,
        /// The left side of `iii.observe`: what is observed. Boxed: a rare
        /// control message should not size every `Message`.
        source: Box<ObserveSource>,
        /// The right side: the function each activation invokes.
        target: ObserveTarget,
        /// The activation's metadata sidecar. Never shown to the host.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_fires: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_in_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_in_flight: Option<u32>,
        /// An agent is behind the observer: declared by the observing
        /// worker, relayed to the function's host. Absent when it declares
        /// none.
        #[serde(
            default,
            deserialize_with = "deserialize_agent",
            skip_serializing_if = "Option::is_none"
        )]
        agent: Option<ObserverAgent>,
    },
    /// Observing worker → engine: dispose an observer it owns.
    Unobserve {
        id: String,
    },
    /// Engine → observing worker: the reply to `observe` (also on replay).
    ObserveResult {
        id: String,
        state: ObserverState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ErrorBody>,
        #[serde(
            default,
            deserialize_with = "deserialize_null_default",
            skip_serializing_if = "Vec::is_empty"
        )]
        warnings: Vec<String>,
    },
    /// Engine → observing worker: every lifecycle transition.
    ObserverStateChanged {
        id: String,
        state: ObserverState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<ErrorBody>,
        #[serde(default)]
        fires: u64,
    },
    /// Engine → host: the `RegisterFunction` success ack, with the full current
    /// observer set. Sent once per registration (and after a re-registration).
    FunctionRegistered {
        id: String,
        #[serde(default = "default_namespace")]
        namespace: String,
        revision: u64,
        /// Whether the SDK may run this function in-process.
        #[serde(default)]
        local_dispatch: bool,
        #[serde(default)]
        observers: Vec<ObserverView>,
        #[serde(
            default,
            deserialize_with = "deserialize_publication_id",
            skip_serializing_if = "Option::is_none"
        )]
        publication_id: Option<Uuid>,
    },
    /// Engine → host: one observer attached to a function the connection
    /// hosts. Awaits `observerack`.
    ObserverAdded {
        function_id: String,
        #[serde(default = "default_namespace")]
        namespace: String,
        revision: u64,
        observer: ObserverView,
    },
    /// Engine → host: one observer detached.
    ObserverRemoved {
        function_id: String,
        #[serde(default = "default_namespace")]
        namespace: String,
        revision: u64,
        id: String,
    },
    /// Host → engine: acknowledges one added observer, or rejects it with
    /// `error` (also later, for an active observer: a late rejection).
    ObserverAck {
        function_id: String,
        /// Echoes `observeradded.namespace`. Absent means the sending
        /// connection's namespace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        id: String,
        revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ErrorBody>,
    },
    /// Host → engine: the matched calls of the functions it hosts, batched.
    InvocationsObserved {
        /// Decoded one by one: an item a newer or buggy SDK got wrong is set
        /// aside on its own instead of failing the whole batch.
        #[serde(default)]
        items: ObservedItems,
    },
    /// Host → engine: periodic local invocation counts and SDK-side drops,
    /// sent only when non-zero.
    LocalInvocationStats {
        window_ms: u64,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        functions: Vec<LocalFunctionStats>,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        dropped_reports: Vec<DroppedReportStats>,
    },
}

// ─────────────────────────────── observe ───────────────────────────────────

/// Engine feature: observers, `functionregistered` and the observe messages.
pub const FEATURE_OBSERVE_V1: &str = "observe.v1";
/// Feature: `observe.v1`, plus a host that delivers its own functions' calls
/// (`invocationresult.matched` and `delivered`, `output_is_input`) and the
/// function options `args_format`, `private` and `observable`.
pub const FEATURE_OBSERVE_V2: &str = "observe.v2";
/// Feature: the connection reads the outcomes an observer fires on from
/// `fires_on` in its announcement, never from `capture` or the legacy `on`. A
/// host without it (0.25, and an rc host that declares `observe.v2`) also
/// gets `on`.
pub const FEATURE_OBSERVE_CAPTURE: &str = "observe.capture";
/// Engine feature: SDKs may run their own functions in-process once the engine
/// confirms them with `functionregistered { local_dispatch: true }`.
pub const FEATURE_LOCAL_DISPATCH_V1: &str = "local-dispatch.v1";
/// What this engine advertises in [`Message::WorkerRegistered`], in this
/// order.
pub const ENGINE_FEATURES: [&str; 7] = [
    FEATURE_OBSERVE_V1,
    FEATURE_OBSERVE_V2,
    FEATURE_OBSERVE_CAPTURE,
    FEATURE_LOCAL_DISPATCH_V1,
    FEATURE_FX_CONTEXT_V1,
    FEATURE_FX_FUNCTION_POLICY_V1,
    FEATURE_FX_PUBLICATION_V1,
];
/// The peer can correlate a registration, its outcome and delivery to that publication.
pub const FEATURE_FX_PUBLICATION_V1: &str = "fx.publication.v1";
/// Engine feature: function registrations enforce marked payload references.
pub const FEATURE_FX_FUNCTION_POLICY_V1: &str = "fx.function-policy.v1";
/// The peer can preserve an engine-owned delivery reference across local calls.
pub const FEATURE_FX_CONTEXT_V1: &str = "fx.context.v1";
/// Worker feature, declared on `engine::workers::register` and never
/// advertised by the engine: the connection receives JSON messages up to
/// 64 MiB, so the engine sends it messages of that size whatever `version` it
/// reports (never to `runtime: "browser"`).
pub const FEATURE_LARGE_MESSAGES_V1: &str = "large-messages.v1";

/// [`ENGINE_FEATURES`] as owned strings, for the wire.
pub fn engine_features() -> Vec<String> {
    ENGINE_FEATURES.iter().map(|f| (*f).to_string()).collect()
}

/// Reads a `features` list leniently: the string elements of an array, and
/// nothing for any other value. A worker's feature list rides on
/// `engine::workers::register`, the call that also fixes the connection's
/// namespace, so a malformed list must cost the worker its features, not its
/// registration.
pub fn deserialize_features<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| match item {
                Value::String(feature) => Some(feature),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

/// The authenticated session lacks permission for the requested operation.
pub const FORBIDDEN: &str = "FORBIDDEN";

/// Error codes, state reasons and drop reasons of observe, exactly as in
/// protocol.md §4. These strings are the wire contract.
pub mod observe_codes {
    // creation and registration
    pub const UNSUPPORTED: &str = "UNSUPPORTED";
    pub const INVALID_ARGS: &str = "INVALID_ARGS";
    /// A registration whose `args_format` is not a valid JSON Schema.
    pub const INVALID_ARGS_FORMAT: &str = "INVALID_ARGS_FORMAT";
    pub const INVALID_FILTER: &str = "INVALID_FILTER";
    pub const INVALID_FILTER_PATH: &str = "INVALID_FILTER_PATH";
    pub const NOT_OBSERVABLE: &str = "NOT_OBSERVABLE";
    pub use super::FORBIDDEN;
    pub const SELF_TARGET: &str = "SELF_TARGET";
    pub const LIMIT_EXCEEDED: &str = "LIMIT_EXCEEDED";
    pub const OBSERVER_ID_CONFLICT: &str = "OBSERVER_ID_CONFLICT";
    pub const OWNER_TIMEOUT: &str = "OWNER_TIMEOUT";
    /// A host's `onObserverAdded` threw a plain error.
    pub const OBSERVE_REJECTED: &str = "OBSERVE_REJECTED";

    // calls through an observer (v2 §4.6)
    pub const OBSERVER_NOT_FOUND: &str = "OBSERVER_NOT_FOUND";
    pub const NOT_FUNCTION_OWNER: &str = "NOT_FUNCTION_OWNER";
    pub const OBSERVER_NOT_ACTIVE: &str = "OBSERVER_NOT_ACTIVE";
    pub const OVERFLOW: &str = "OVERFLOW";
    pub const LOOP_GUARD: &str = "LOOP_GUARD";

    // state reasons
    pub const OWNER_UNAVAILABLE: &str = "OWNER_UNAVAILABLE";
    pub const TARGET_UNAVAILABLE: &str = "TARGET_UNAVAILABLE";
    pub const OBSERVER_DISCONNECTED: &str = "OBSERVER_DISCONNECTED";
    pub const EXPIRED: &str = "EXPIRED";
    pub const MAX_FIRES: &str = "MAX_FIRES";
    pub const UNOBSERVED: &str = "UNOBSERVED";

    // drop reasons (also LOOP_GUARD, MAX_FIRES, OVERFLOW above)
    pub const INACTIVE: &str = "INACTIVE";
    pub const REPORTER_NOT_OWNER: &str = "REPORTER_NOT_OWNER";
    /// SDK-side, reported through `localinvocationstats`.
    pub const BUFFER_FULL: &str = "BUFFER_FULL";
    /// SDK-side, reported through `localinvocationstats`.
    pub const TOO_LARGE: &str = "TOO_LARGE";
    /// SDK-side: report items lost to a closed connection, reported through
    /// `localinvocationstats`.
    pub const DISCONNECTED: &str = "DISCONNECTED";
}

/// Declares a wire enum carried as a lowercase string, with an
/// `Unknown(String)` catch-all: a value added by a newer peer decodes instead of
/// failing the whole frame (a `capture` array, an observer `state`), and
/// re-encodes unchanged. Whoever acts on the value decides what an unknown one
/// means.
macro_rules! wire_string_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident => $wire:literal, )+
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum $name {
            $( $(#[$vmeta])* $variant, )+
            /// A value this engine does not know, kept verbatim.
            Unknown(String),
        }

        impl $name {
            pub fn as_str(&self) -> &str {
                match self {
                    $( Self::$variant => $wire, )+
                    Self::Unknown(other) => other,
                }
            }

            pub fn is_known(&self) -> bool {
                !matches!(self, Self::Unknown(_))
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                match value {
                    $( $wire => Self::$variant, )+
                    other => Self::Unknown(other.to_string()),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                Ok(Self::from(value.as_str()))
            }
        }
    };
}

wire_string_enum! {
    /// What an activation ships to the target.
    pub enum Capture {
        Input => "input",
        Output => "output",
        Error => "error",
        Caller => "caller",
        Metadata => "metadata",
    }
}

/// Decision 62: `["input", "output", "caller"]`, so the default fires on
/// success only and carries the call's `metadata` only when asked for.
pub fn default_capture() -> Vec<Capture> {
    vec![Capture::Input, Capture::Output, Capture::Caller]
}

wire_string_enum! {
    /// Observer lifecycle states (protocol.md §3.3), aligned with the language
    /// spec.
    pub enum ObserverState {
        Pending => "pending",
        Active => "active",
        Suspended => "suspended",
        Error => "error",
        Disposed => "disposed",
    }
}

wire_string_enum! {
    /// Outcome of a reported invocation.
    pub enum InvocationStatus {
        Success => "success",
        Error => "error",
    }
}

fn empty_object() -> Value {
    Value::Object(serde_json::Map::new())
}

/// `RegisterFunction.observe`: the object a 0.25 SDK sends to describe a
/// function's observers. The engine reads `delivery` and `allow`; every other
/// key is decoded, kept for re-encoding and ignored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ObserveDescriptor {
    /// `auto` (or absent) is the only delivery this engine accepts: any other
    /// value refuses the registration with `UNSUPPORTED`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    /// Absent means `true`. `false` registers the function as
    /// `observable: false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow: Option<bool>,
    /// The keys this engine ignores, as they arrived.
    #[serde(flatten)]
    pub ignored: serde_json::Map<String, Value>,
}

impl ObserveDescriptor {
    /// The delivery this engine accepts: `delivery` absent or `auto`.
    pub fn is_supported(&self) -> bool {
        self.delivery
            .as_deref()
            .is_none_or(|delivery| delivery == "auto")
    }

    pub fn allow(&self) -> bool {
        self.allow.unwrap_or(true)
    }
}

/// The left side of `iii.observe`: the observed function, its args and filters,
/// and what to `capture`. `capture` alone decides which outcomes fire the
/// target and what its payload carries. Absent fields stay absent; the
/// accessors apply the defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObserveSource {
    pub function_id: String,
    /// Same resolution as `InvokeFunction.namespace`: absent means `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// For the worker that hosts the function, validated against its
    /// `args_format`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
    /// filters.md. Absent or `{}` matches every event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<Vec<Capture>>,
    /// Deprecated: an older SDK's `on` (`success` | `error` | `complete`),
    /// kept as it arrived. The engine translates it at registration
    /// (decision 60) and refuses any other value with `INVALID_ARGS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<Value>,
    /// Deprecated: an older SDK's `deliver` (`envelope` | `input` |
    /// `output`), translated like `on`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliver: Option<Value>,
    /// Engine-internal, never on the wire: the target receives the observed
    /// input alone instead of the payload (the engine's own observers).
    #[serde(skip)]
    pub raw_input: bool,
}

impl ObserveSource {
    pub fn capture(&self) -> Vec<Capture> {
        self.capture.clone().unwrap_or_else(default_capture)
    }

    /// The deprecated fields this source carries, as `source.<field>`.
    pub fn legacy_fields(&self) -> Vec<&'static str> {
        [
            (self.on.is_some(), "source.on"),
            (self.deliver.is_some(), "source.deliver"),
        ]
        .into_iter()
        .filter_map(|(present, field)| present.then_some(field))
        .collect()
    }
}

/// The right side of `iii.observe`: a registered function.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObserveTarget {
    pub function_id: String,
    /// Absent means `default`, as for `InvokeFunction`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

/// The worker that observes, as the engine knows it when it announces the
/// observer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservingWorker {
    /// The observing connection's id, stamped by the engine; the nil UUID for
    /// an observer the engine owns. The worker that takes an observer over
    /// from the one it replaces is not announced, so the id can go stale.
    pub worker_id: String,
    /// The name the observing worker declared for itself, no proof of who it
    /// is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_name: Option<String>,
    pub namespace: String,
}

/// The agent behind an observer, as the observing worker (the one that runs
/// the agent) declares it. The engine relays it and checks nothing but the
/// length of `id`. Its absence does not mean that a person observes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ObserverAgent {
    /// The observing worker's own id for the agent (a session id, for
    /// example), at most 128 bytes. An empty one counts as none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// An observer as its function's host sees it (`functionregistered`,
/// `observeradded`): never its metadata or policy. The engine always sends
/// `capture` resolved, so the default here only matters when decoding a
/// sparse frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObserverView {
    pub id: String,
    /// `{}` for an observer without args.
    #[serde(default = "empty_object")]
    pub args: Value,
    /// The observer's filters, normalized (filters.md §5).
    #[serde(default = "empty_object")]
    pub filters: Value,
    /// Target function id; its namespace is not disclosed.
    pub target: String,
    #[serde(default = "default_capture")]
    pub capture: Vec<Capture>,
    /// The outcomes the observer fires on: `success`, `error` or both.
    /// Never empty from this engine; absent from an older one's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fires_on: Vec<String>,
    /// For a host without `observe.capture` (0.25, rc) only, which decides the outcomes
    /// that fire from it alone: `error` or `complete` as `capture` implies,
    /// absent for success. Deprecated with those hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
    /// Who observes. Always sent by this engine; absent from an older one's,
    /// which cannot say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<ObservingWorker>,
    /// The agent behind the observer, when its observing worker declares one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<ObserverAgent>,
}

/// Who made an invocation (README §4.3). Every field is optional on the wire:
/// SDKs assert `function_id` / `invocation_id` / `parent`, the engine stamps
/// `worker_id` / `worker_name` from the connection.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Caller {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_name: Option<String>,
    /// The handler the call was made from; absent for top-level calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    /// The caller of that handler, one level only: a deeper `parent` on the
    /// wire is not decoded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ParentCaller>,
}

/// [`Caller::parent`]: a caller without a parent of its own.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ParentCaller {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
}

/// `InvokeFunction.activation`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Activation {
    pub observer_id: String,
    /// Engine→worker: unique per activation. Absent on a host's call through
    /// an observer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_id: Option<String>,
}

/// One item of `invocationsobserved`: a local call of a function the
/// reporting connection hosts, with the observers its delivery matched.
///
/// `input` / `output` / `error` / `metadata` keep `null` apart from absent: a
/// function that returned `null` is not one whose output was not captured.
/// They stay the JSON text the host sent ([`RawJson`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservedItem {
    pub function_id: String,
    /// Absent means the reporting connection's namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub invocation_id: String,
    /// The observers the host's delivery matched.
    #[serde(default)]
    pub matched: Vec<String>,
    pub status: InvocationStatus,
    #[serde(
        default,
        deserialize_with = "deserialize_present_raw",
        skip_serializing_if = "Option::is_none"
    )]
    pub input: Option<RawJson>,
    #[serde(
        default,
        deserialize_with = "deserialize_present_raw",
        skip_serializing_if = "Option::is_none"
    )]
    pub output: Option<RawJson>,
    /// `{ code, message, stacktrace? }`, as in `InvocationResult.error`.
    #[serde(
        default,
        deserialize_with = "deserialize_present_raw",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<RawJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<Caller>,
    #[serde(
        default,
        deserialize_with = "deserialize_present_raw",
        skip_serializing_if = "Option::is_none"
    )]
    pub metadata: Option<RawJson>,
    pub started_at_ms: u64,
    pub duration_ms: f64,
    #[serde(default)]
    pub observe_depth: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baggage: Option<String>,
    /// The handler returned its input: the item carries it once, as `input`,
    /// and `output` is the same value.
    #[serde(
        default,
        deserialize_with = "deserialize_null_default",
        skip_serializing_if = "is_false"
    )]
    pub output_is_input: bool,
}

/// The items of one `invocationsobserved`. Each is decoded on its own, its
/// payloads kept as JSON text ([`RawJson`]): an item a newer or buggy SDK got
/// wrong lands in `rejected` instead of failing the batch. Only `items` is on
/// the wire.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ObservedItems {
    pub items: Vec<ObservedItem>,
    pub rejected: Vec<RejectedItem>,
}

/// An `invocationsobserved` item that did not decode.
#[derive(Debug, Clone, PartialEq)]
pub struct RejectedItem {
    /// The function it named, when that much was readable.
    pub function_id: Option<String>,
    pub reason: String,
}

impl From<Vec<ObservedItem>> for ObservedItems {
    fn from(items: Vec<ObservedItem>) -> Self {
        Self {
            items,
            rejected: Vec::new(),
        }
    }
}

impl Serialize for ObservedItems {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(&self.items)
    }
}

impl<'de> Deserialize<'de> for ObservedItems {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Through `Message`, whose tag buffers the frame first, there is no
        // raw text left to lend: each item is decoded, then encoded again
        // for `ObservedItem::from_value_lenient` (see `Message::from_frame`).
        let mut out = ObservedItems::default();
        match Value::deserialize(deserializer)? {
            Value::Null => {}
            Value::Array(raw) => {
                for item in raw {
                    match ObservedItem::from_value_lenient(item) {
                        Ok(item) => out.items.push(item),
                        Err(rejected) => out.rejected.push(rejected),
                    }
                }
            }
            _ => out.rejected.push(RejectedItem {
                function_id: None,
                reason: "`items` is not an array".to_string(),
            }),
        }
        Ok(out)
    }
}

impl ObservedItem {
    /// Builds an item from its JSON value: encoded once and read as
    /// [`ObservedItem::from_raw_lenient`] reads an item off a frame.
    pub fn from_value_lenient(value: Value) -> Result<ObservedItem, RejectedItem> {
        Self::from_raw_lenient(&value.to_string())
    }

    /// Builds an item from its JSON text, each payload field left the raw
    /// text it is. Unknown fields are ignored and a field given twice reads
    /// as its last value, as in a decoded object; an unknown `status` is kept
    /// (as [`InvocationStatus::Unknown`]) for the engine to drop.
    pub fn from_raw_lenient(text: &str) -> Result<ObservedItem, RejectedItem> {
        let Ok(fields) = serde_json::from_str::<RawItemFields>(text) else {
            return Err(RejectedItem {
                function_id: None,
                reason: "not an object".to_string(),
            });
        };
        let Some(function_id) = fields.function_id.and_then(decode_raw::<String>) else {
            return Err(RejectedItem {
                function_id: None,
                reason: "`function_id` is missing or not a string".to_string(),
            });
        };
        let reject = |field: &str| RejectedItem {
            function_id: Some(function_id.clone()),
            reason: format!("`{field}` is missing or malformed"),
        };

        let namespace = optional_string(fields.namespace).map_err(|_| reject("namespace"))?;
        let Some(invocation_id) = fields.invocation_id.and_then(decode_raw::<String>) else {
            return Err(reject("invocation_id"));
        };
        let matched = match present(fields.matched) {
            None => Vec::new(),
            Some(ids) => decode_raw::<Vec<String>>(ids).ok_or_else(|| reject("matched"))?,
        };
        let Some(status) = fields.status.and_then(decode_raw::<String>) else {
            return Err(reject("status"));
        };
        let caller = match present(fields.caller) {
            None => None,
            // Through a value, as a decoded item reads it: a key given twice
            // keeps its last value.
            Some(caller) => Some(
                decode_raw::<Value>(caller)
                    .and_then(|caller| serde_json::from_value(caller).ok())
                    .ok_or_else(|| reject("caller"))?,
            ),
        };
        let started_at_ms = fields
            .started_at_ms
            .and_then(decode_raw::<u64>)
            .ok_or_else(|| reject("started_at_ms"))?;
        let duration_ms = fields
            .duration_ms
            .and_then(decode_raw::<f64>)
            .ok_or_else(|| reject("duration_ms"))?;
        let observe_depth = match present(fields.observe_depth) {
            None => 0,
            Some(depth) => decode_raw::<u64>(depth)
                .and_then(|depth| u32::try_from(depth).ok())
                .ok_or_else(|| reject("observe_depth"))?,
        };
        let traceparent = optional_string(fields.traceparent).map_err(|_| reject("traceparent"))?;
        let baggage = optional_string(fields.baggage).map_err(|_| reject("baggage"))?;
        let output_is_input = match present(fields.output_is_input) {
            None => false,
            Some(flag) => decode_raw::<bool>(flag).ok_or_else(|| reject("output_is_input"))?,
        };

        Ok(ObservedItem {
            function_id,
            namespace,
            invocation_id,
            matched,
            status: InvocationStatus::from(status.as_str()),
            input: fields.input.map(RawJson::of),
            output: fields.output.map(RawJson::of),
            error: fields.error.map(RawJson::of),
            caller,
            metadata: fields.metadata.map(RawJson::of),
            started_at_ms,
            duration_ms,
            observe_depth,
            traceparent,
            baggage,
            output_is_input,
        })
    }
}

/// A JSON value kept as its text: an `invocationsobserved` payload, read off
/// the frame without being decoded, sent on as is, and decoded only for a
/// reader that needs a [`Value`]. Always valid JSON; two are equal when their
/// texts are.
#[derive(Clone, PartialEq, Eq)]
pub struct RawJson(Arc<str>);

impl RawJson {
    /// `value`'s JSON text.
    pub fn from_value(value: &Value) -> Self {
        Self(Arc::from(value.to_string()))
    }

    fn of(raw: &RawValue) -> Self {
        Self(Arc::from(raw.get()))
    }

    /// Its JSON text.
    pub fn get(&self) -> &str {
        &self.0
    }

    /// Its JSON text, shared.
    pub fn into_shared(self) -> Arc<str> {
        self.0
    }

    /// The value it encodes; `None` for valid JSON a [`Value`] cannot hold
    /// (a number out of range, nesting past the decoder's limit).
    pub fn to_value(&self) -> Option<Value> {
        serde_json::from_str(&self.0).ok()
    }
}

impl fmt::Debug for RawJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for RawJson {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Valid JSON: written as it is.
        let raw: &RawValue = serde_json::from_str(&self.0).map_err(serde::ser::Error::custom)?;
        raw.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RawJson {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Box::<RawValue>::deserialize(deserializer).map(|raw| Self::of(&raw))
    }
}

/// A raw field unless absent or `null`, which an optional field reads alike.
fn present(raw: Option<&RawValue>) -> Option<&RawValue> {
    raw.filter(|raw| raw.get() != "null")
}

/// A raw field decoded as a `T`; `None` when it is not one.
fn decode_raw<'a, T: Deserialize<'a>>(raw: &'a RawValue) -> Option<T> {
    serde_json::from_str(raw.get()).ok()
}

/// An optional string field: `Err` when present and not a string.
fn optional_string(raw: Option<&RawValue>) -> Result<Option<String>, ()> {
    match present(raw) {
        None => Ok(None),
        Some(raw) => decode_raw(raw).map(Some).ok_or(()),
    }
}

/// The fields of one `invocationsobserved` item, each the raw JSON text it
/// was given, for [`ObservedItem::from_raw_lenient`] to read.
#[derive(Default)]
struct RawItemFields<'a> {
    function_id: Option<&'a RawValue>,
    namespace: Option<&'a RawValue>,
    invocation_id: Option<&'a RawValue>,
    matched: Option<&'a RawValue>,
    status: Option<&'a RawValue>,
    input: Option<&'a RawValue>,
    output: Option<&'a RawValue>,
    error: Option<&'a RawValue>,
    caller: Option<&'a RawValue>,
    metadata: Option<&'a RawValue>,
    started_at_ms: Option<&'a RawValue>,
    duration_ms: Option<&'a RawValue>,
    observe_depth: Option<&'a RawValue>,
    traceparent: Option<&'a RawValue>,
    baggage: Option<&'a RawValue>,
    output_is_input: Option<&'a RawValue>,
}

/// The fields of an `invocationsobserved` item the engine reads.
#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum ItemField {
    FunctionId,
    Namespace,
    InvocationId,
    Matched,
    Status,
    Input,
    Output,
    Error,
    Caller,
    Metadata,
    StartedAtMs,
    DurationMs,
    ObserveDepth,
    Traceparent,
    Baggage,
    OutputIsInput,
    #[serde(other)]
    Unknown,
}

impl<'de> Deserialize<'de> for RawItemFields<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;

        impl<'de> serde::de::Visitor<'de> for Fields {
            type Value = RawItemFields<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an invocationsobserved item")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut fields = RawItemFields::default();
                while let Some(field) = map.next_key()? {
                    let slot = match field {
                        ItemField::FunctionId => &mut fields.function_id,
                        ItemField::Namespace => &mut fields.namespace,
                        ItemField::InvocationId => &mut fields.invocation_id,
                        ItemField::Matched => &mut fields.matched,
                        ItemField::Status => &mut fields.status,
                        ItemField::Input => &mut fields.input,
                        ItemField::Output => &mut fields.output,
                        ItemField::Error => &mut fields.error,
                        ItemField::Caller => &mut fields.caller,
                        ItemField::Metadata => &mut fields.metadata,
                        ItemField::StartedAtMs => &mut fields.started_at_ms,
                        ItemField::DurationMs => &mut fields.duration_ms,
                        ItemField::ObserveDepth => &mut fields.observe_depth,
                        ItemField::Traceparent => &mut fields.traceparent,
                        ItemField::Baggage => &mut fields.baggage,
                        ItemField::OutputIsInput => &mut fields.output_is_input,
                        ItemField::Unknown => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                            continue;
                        }
                    };
                    // A field given twice: its last value, as in a decoded
                    // object.
                    *slot = Some(map.next_value()?);
                }
                Ok(fields)
            }
        }

        deserializer.deserialize_map(Fields)
    }
}

/// The text an `invocationsobserved` frame starts with as the SDKs write it.
const OBSERVED_FRAME_HEAD: &[u8] = br#"{"type":"invocationsobserved""#;

/// The fields of an `invocationsobserved` frame [`Message::from_frame`]
/// reads.
#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum FrameField {
    Type,
    Items,
    #[serde(other)]
    Unknown,
}

/// An `invocationsobserved` frame's items, read in the one pass that scans
/// the frame (see [`Message::from_frame`]).
struct ObservedFrame(ObservedItems);

impl<'de> Deserialize<'de> for ObservedFrame {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Frame;

        impl<'de> serde::de::Visitor<'de> for Frame {
            type Value = ObservedFrame;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an invocationsobserved frame")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error;
                let (mut tagged, mut items) = (false, None);
                while let Some(field) = map.next_key()? {
                    match field {
                        FrameField::Type if !tagged => {
                            tagged = map.next_value::<&str>()? == "invocationsobserved";
                            if !tagged {
                                return Err(A::Error::custom("another type"));
                            }
                        }
                        FrameField::Items if items.is_none() => {
                            items = Some(map.next_value::<RawItems>()?.0);
                        }
                        // Given twice: what `Message` makes of it.
                        FrameField::Type | FrameField::Items => {
                            return Err(A::Error::custom("a field given twice"));
                        }
                        FrameField::Unknown => {
                            map.next_value::<serde::de::IgnoredAny>()?;
                        }
                    }
                }
                if !tagged {
                    return Err(A::Error::custom("no type"));
                }
                Ok(ObservedFrame(items.unwrap_or_default()))
            }
        }

        deserializer.deserialize_map(Frame)
    }
}

/// An `invocationsobserved` frame's `items`: `null` as none, an array as its
/// items, each decoded on its own off its raw text. Anything else is refused,
/// for `Message` to read it as one rejected item.
struct RawItems(ObservedItems);

impl<'de> Deserialize<'de> for RawItems {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Items;

        impl<'de> serde::de::Visitor<'de> for Items {
            type Value = RawItems;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an array of items, or null")
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawItems(ObservedItems::default()))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = ObservedItems::default();
                while let Some(item) = seq.next_element::<&'de RawValue>()? {
                    match ObservedItem::from_raw_lenient(item.get()) {
                        Ok(item) => out.items.push(item),
                        Err(rejected) => out.rejected.push(rejected),
                    }
                }
                Ok(RawItems(out))
            }
        }

        deserializer.deserialize_any(Items)
    }
}

/// Reads the `type` of a frame that does not start with it: Python writes it
/// last and Go sorts the keys.
#[derive(Deserialize)]
struct FrameTag<'a> {
    #[serde(rename = "type", borrow)]
    kind: std::borrow::Cow<'a, str>,
}

/// [`Message::InvokeFunction`]'s fields, read straight off a frame's text.
///
/// `deny_unknown_fields` keeps the decoders alike: a field this struct does
/// not name is left to [`PayloadOnce`] or `Message`, which check a value they
/// ignore more strictly than serde_json skips one.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvokeFunctionFrame {
    #[serde(rename = "type")]
    _kind: serde::de::IgnoredAny,
    #[serde(default, deserialize_with = "crate::fx::context::FxReference::present")]
    fx_context: Option<crate::fx::context::FxReference>,
    #[serde(default)]
    invocation_id: Option<Uuid>,
    function_id: String,
    data: Value,
    traceparent: Option<String>,
    baggage: Option<String>,
    action: Option<CallAction>,
    #[serde(default)]
    metadata: Option<std::sync::Arc<Value>>,
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lenient")]
    caller: Option<Box<Caller>>,
    #[serde(default, deserialize_with = "deserialize_lenient")]
    observe_depth: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_lenient")]
    activation: Option<Activation>,
    #[serde(default, deserialize_with = "deserialize_publication_id")]
    publication_id: Option<Uuid>,
}

/// [`Message::InvocationResult`]'s fields, as [`InvokeFunctionFrame`] is for
/// a call.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvocationResultFrame {
    #[serde(rename = "type")]
    _kind: serde::de::IgnoredAny,
    invocation_id: Uuid,
    function_id: String,
    #[serde(default, deserialize_with = "deserialize_present")]
    result: Option<Value>,
    error: Option<ErrorBody>,
    traceparent: Option<String>,
    baggage: Option<String>,
    #[serde(default, deserialize_with = "deserialize_matched")]
    matched: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_only_true")]
    delivered: bool,
}

/// The `type` of a frame, an object. `None` when it does not read as one.
pub(crate) fn frame_kind(text: &str) -> Option<std::borrow::Cow<'_, str>> {
    let object = text.trim_ascii_start();
    if !object.starts_with('{') {
        return None;
    }
    match object.strip_prefix(r#"{"type":""#) {
        // An escape in it matches no type, and goes to `Message`.
        Some(rest) => Some(rest.split_once('"')?.0.into()),
        None => serde_json::from_str::<FrameTag>(text).ok().map(|t| t.kind),
    }
}

/// A frame of a call or a report of calls, decoded in one pass.
///
/// `Message` is tagged by a field inside the object, so serde first buffers
/// the whole frame, payload included, as a tree of its own and then decodes
/// that tree. Knowing the type first, the frame decodes straight into its
/// fields. `None` leaves the frame to [`PayloadOnce`] or `Message`: another
/// type, or one this pass does not take, for the same result or the same error.
///
/// An `invocationsobserved` frame whose `type` is not its first field comes
/// here too, and is read by the pass [`Message::from_frame`] uses for one.
fn hot_frame(text: &str) -> Option<Message> {
    const INVOKE: &str = "invokefunction";
    const RESULT: &str = "invocationresult";
    const OBSERVED: &str = "invocationsobserved";

    match &*frame_kind(text)? {
        INVOKE => {
            let frame: InvokeFunctionFrame = serde_json::from_str(text).ok()?;
            Some(Message::InvokeFunction {
                fx_context: frame.fx_context,
                invocation_id: frame.invocation_id,
                function_id: frame.function_id,
                data: frame.data,
                traceparent: frame.traceparent,
                baggage: frame.baggage,
                action: frame.action,
                metadata: frame.metadata,
                namespace: frame.namespace,
                caller: frame.caller,
                observe_depth: frame.observe_depth,
                activation: frame.activation,
                publication_id: frame.publication_id,
            })
        }
        RESULT => {
            let frame: InvocationResultFrame = serde_json::from_str(text).ok()?;
            Some(Message::InvocationResult {
                invocation_id: frame.invocation_id,
                function_id: frame.function_id,
                result: frame.result,
                error: frame.error,
                traceparent: frame.traceparent,
                baggage: frame.baggage,
                matched: frame.matched,
                delivered: frame.delivered,
            })
        }
        OBSERVED => {
            let ObservedFrame(items) = serde_json::from_str(text).ok()?;
            Some(Message::InvocationsObserved { items })
        }
        _ => None,
    }
}

/// A frame whose payload (a call's `data`, an answer's `result`) is decoded
/// once. A field, `type`, says which message a frame is, so the decoder
/// derived for `Message` first keeps the whole frame as a tree and then builds
/// the message out of it: a payload is built twice. Here the same decoder is
/// given the frame with `null` in the payload's place, while the payload is
/// read straight into the [`Value`] the message ends up with.
///
/// Every other field is still read by `Message` itself, whatever the order.
/// There is no second list of its fields that a new one could be missing from.
/// Only the two payload fields are filled in here, with the value as it is: a
/// `deserialize_with` that changes it would have to be applied here too.
struct PayloadOnce(Message);

/// Frames shorter than this that [`hot_frame`] does not take (a ping, most
/// registrations) are left to `Message`: [`PayloadOnce`] has a small cost of
/// its own, and saves nothing on them.
const PAYLOAD_ONCE_FROM_BYTES: usize = 256;

impl<'de> Deserialize<'de> for PayloadOnce {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Frame;

        impl<'de> serde::de::Visitor<'de> for Frame {
            type Value = PayloadOnce;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a message")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::{Error, value::MapAccessDeserializer};
                let mut payload = None;
                let mut message = Message::deserialize(MapAccessDeserializer::new(FrameFields {
                    map,
                    payload: &mut payload,
                    next: None,
                }))?;
                match (&mut message, payload) {
                    (_, None) => {}
                    (Message::InvokeFunction { data, .. }, Some((PayloadField::Data, value))) => {
                        *data = value;
                    }
                    (
                        Message::InvocationResult { result, .. },
                        Some((PayloadField::Result, value)),
                    ) => *result = Some(value),
                    // A field of that name in another message.
                    _ => return Err(A::Error::custom("not this message's payload")),
                }
                Ok(PayloadOnce(message))
            }
        }

        deserializer.deserialize_map(Frame)
    }
}

/// The fields a payload is in: `InvokeFunction.data`, `InvocationResult.result`.
#[derive(Clone, Copy)]
enum PayloadField {
    Data,
    Result,
}

impl PayloadField {
    fn of(key: &str) -> Option<Self> {
        match key {
            "data" => Some(Self::Data),
            "result" => Some(Self::Result),
            _ => None,
        }
    }
}

/// The fields of a frame as [`PayloadOnce`] gives them to `Message`: the
/// payload as `null`, its value set aside in `payload`.
struct FrameFields<'p, A> {
    map: A,
    payload: &'p mut Option<(PayloadField, Value)>,
    /// The payload whose key was just read.
    next: Option<PayloadField>,
}

impl<'de, A: serde::de::MapAccess<'de>> serde::de::MapAccess<'de> for FrameFields<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        self.map.next_key_seed(FrameKey {
            seed,
            next: &mut self.next,
        })
    }

    fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, A::Error> {
        use serde::de::{Error, IntoDeserializer};
        let Some(field) = self.next.take() else {
            return self.map.next_value_seed(seed);
        };
        if self.payload.is_some() {
            return Err(A::Error::custom("more than one payload"));
        }
        *self.payload = Some((field, self.map.next_value()?));
        seed.deserialize(().into_deserializer())
    }
}

/// A key of [`FrameFields`], noted in `next` if it is a payload's on its way
/// to `seed`.
struct FrameKey<'p, K> {
    seed: K,
    next: &'p mut Option<PayloadField>,
}

impl<'de, K: serde::de::DeserializeSeed<'de>> serde::de::DeserializeSeed<'de> for FrameKey<'_, K> {
    type Value = K::Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, key: D) -> Result<K::Value, D::Error> {
        key.deserialize_str(self)
    }
}

impl<'de, K: serde::de::DeserializeSeed<'de>> serde::de::Visitor<'de> for FrameKey<'_, K> {
    type Value = K::Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a field's name")
    }

    fn visit_borrowed_str<E: serde::de::Error>(self, key: &'de str) -> Result<K::Value, E> {
        *self.next = PayloadField::of(key);
        self.seed
            .deserialize(serde::de::value::BorrowedStrDeserializer::new(key))
    }

    /// A key with escapes in it.
    fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<K::Value, E> {
        *self.next = PayloadField::of(key);
        self.seed
            .deserialize(serde::de::value::StrDeserializer::new(key))
    }
}

impl Message {
    /// Decodes a frame a worker sent, as `serde_json::from_str::<Message>`
    /// does: the same message, or the same error. One case differs: where a
    /// pass below skips an unknown field (in an error, or beside the items of a
    /// report), it does not check that field's value.
    ///
    /// The frames that carry the payloads of calls are not kept as a tree
    /// first:
    ///
    /// - `invocationsobserved`, written as the SDKs write it (`type` first), is
    ///   read in one pass, its items' payloads kept as the raw text they came
    ///   in ([`RawJson`]).
    /// - `invokefunction` and `invocationresult` are read in one pass too
    ///   ([`hot_frame`]).
    /// - One of those two that this pass does not take, as with a field that it
    ///   does not know, goes to [`PayloadOnce`], from 256 bytes on.
    ///
    /// What these don't take (a field given twice, malformed JSON) is left to
    /// `Message`, which decodes it or says what is wrong with it.
    pub fn from_frame(text: &str) -> serde_json::Result<Message> {
        if text.as_bytes().starts_with(OBSERVED_FRAME_HEAD) {
            if let Ok(ObservedFrame(items)) = serde_json::from_str(text) {
                return Ok(Message::InvocationsObserved { items });
            }
        } else if let Some(message) = hot_frame(text) {
            return Ok(message);
        } else if text.len() >= PAYLOAD_ONCE_FROM_BYTES
            && let Ok(PayloadOnce(message)) = serde_json::from_str(text)
        {
            return Ok(message);
        }
        serde_json::from_str(text)
    }

    /// [`Message::from_frame`] for a binary frame.
    pub fn from_frame_bytes(bytes: &[u8]) -> serde_json::Result<Message> {
        match std::str::from_utf8(bytes) {
            Ok(text) => Self::from_frame(text),
            Err(_) => serde_json::from_slice(bytes),
        }
    }
}

/// Per-function counts in `localinvocationstats`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalFunctionStats {
    pub function_id: String,
    pub count: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub errors: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub duration_ms_sum: f64,
}

/// SDK-side report drops in `localinvocationstats`. `reason` is a drop reason
/// from [`observe_codes`] (`BUFFER_FULL`, `TOO_LARGE`, `DISCONNECTED`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DroppedReportStats {
    pub function_id: String,
    pub reason: String,
    pub count: u64,
}

pub use iii_engine_observability::metrics::WorkerMetrics;

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stacktrace: Option<String>,
    /// Caller-facing data, never an authorization input or telemetry attribute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<serde_json::Map<String, Value>>>,
}

impl ErrorBody {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            stacktrace: None,
            details: None,
        }
    }

    pub fn with_details(mut self, details: serde_json::Map<String, Value>) -> Self {
        self.details = Some(Box::new(details));
        self
    }
}

impl std::fmt::Debug for ErrorBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErrorBody")
            .field("code", &self.code)
            .field("message", &self.message)
            .field("stacktrace", &self.stacktrace)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for ErrorBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ChannelDirection {
    #[default]
    Read,
    Write,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
pub struct StreamChannelRef {
    pub channel_id: String,
    pub access_key: String,
    pub direction: ChannelDirection,
}

/// The text of an engine-to-worker `invokefunction` whose `data` is already
/// encoded: the message [`Message::InvokeFunction`] with these fields is,
/// with `data` written last (and no `action` or `namespace`, which no
/// invocation the engine sends a worker carries). The activations of one
/// observed event share its encoded payloads this way instead of each
/// copying and encoding them, also while they wait for the connection's
/// writer: the text stays in `data`'s pieces, and the writer sends the
/// pieces without joining them. A frame of up to
/// [`INVOKE_FRAME_WHOLE_UP_TO`] bytes is written whole instead. `Err` gives
/// `data` back when a field does not encode (not expected: every one does).
#[allow(clippy::too_many_arguments)]
pub fn invoke_frame(
    invocation_id: Option<Uuid>,
    function_id: &str,
    data: crate::invocation::encoded::EncodedJson,
    traceparent: Option<&str>,
    baggage: Option<&str>,
    metadata: Option<&Value>,
    caller: Option<&Caller>,
    observe_depth: Option<u32>,
    activation: Option<&Activation>,
) -> Result<crate::invocation::encoded::EncodedJson, crate::invocation::encoded::EncodedJson> {
    invoke_frame_with_fx(
        invocation_id,
        function_id,
        data,
        traceparent,
        baggage,
        metadata,
        caller,
        observe_depth,
        activation,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn invoke_frame_with_fx(
    invocation_id: Option<Uuid>,
    function_id: &str,
    data: crate::invocation::encoded::EncodedJson,
    traceparent: Option<&str>,
    baggage: Option<&str>,
    metadata: Option<&Value>,
    caller: Option<&Caller>,
    observe_depth: Option<u32>,
    activation: Option<&Activation>,
    fx_context: Option<crate::fx::context::FxReference>,
    publication_id: Option<Uuid>,
) -> Result<crate::invocation::encoded::EncodedJson, crate::invocation::encoded::EncodedJson> {
    /// Every field of `Message::InvokeFunction` but `data`, written as it
    /// writes them.
    #[derive(Serialize)]
    struct Head<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        invocation_id: Option<Uuid>,
        function_id: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        traceparent: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        baggage: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        metadata: Option<&'a Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        caller: Option<&'a Caller>,
        #[serde(skip_serializing_if = "Option::is_none")]
        observe_depth: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        activation: Option<&'a Activation>,
        #[serde(skip_serializing_if = "Option::is_none")]
        fx_context: Option<crate::fx::context::FxReference>,
        #[serde(skip_serializing_if = "Option::is_none")]
        publication_id: Option<Uuid>,
    }
    let Ok(mut head) = serde_json::to_string(&Head {
        kind: "invokefunction",
        invocation_id,
        function_id,
        traceparent,
        baggage,
        metadata,
        caller,
        observe_depth,
        activation,
        fx_context,
        publication_id,
    }) else {
        return Err(data);
    };
    // `head` is an object with at least `type` and `function_id`: `data`
    // goes before its closing brace.
    head.pop();
    head.push_str(",\"data\":");
    if head.len() + data.len() < INVOKE_FRAME_WHOLE_UP_TO {
        head.reserve_exact(data.len() + 1);
        data.write_to(&mut head);
        head.push('}');
        return Ok(crate::invocation::encoded::EncodedJson::owned(head));
    }
    Ok(data.enclosed(head, "}"))
}

/// The largest `invokefunction` frame [`invoke_frame`] writes whole, in one
/// piece, instead of sharing `data`'s pieces. The writer joins a frame of up
/// to 1 MiB into one text when it sends it anyway, so for a small frame the
/// pieces would only add allocations (three per activation) and a second
/// copy while saving little memory as it waits.
pub const INVOKE_FRAME_WHOLE_UP_TO: usize = 2 * 1024;

#[cfg(test)]
mod tests {
    use super::{CallAction, DEFAULT_NAMESPACE, Message, effective_namespace};
    use crate::{
        invocation::{auth::HttpAuthConfig, method::HttpMethod},
        protocol::HttpInvocationRef,
    };

    #[test]
    fn invocation_result_null_stays_null_and_absent_stays_absent() {
        let id = "8d3c6f9e-0f4b-4e6a-9c1d-2b3a4c5d6e7f";
        let with_null = format!(
            r#"{{"type":"invocationresult","invocation_id":"{id}","function_id":"state::get","result":null}}"#
        );
        let message: Message = serde_json::from_str(&with_null).expect("null result parses");
        let Message::InvocationResult { result, error, .. } = &message else {
            panic!("unexpected variant");
        };
        assert_eq!(result, &Some(serde_json::Value::Null));
        assert!(error.is_none());
        let wire = serde_json::to_string(&message).expect("serializes");
        assert!(
            wire.contains(r#""result":null"#),
            "null must stay on the wire: {wire}"
        );

        let absent = format!(
            r#"{{"type":"invocationresult","invocation_id":"{id}","function_id":"fire::forget"}}"#
        );
        let message: Message = serde_json::from_str(&absent).expect("absent result parses");
        let Message::InvocationResult { result, .. } = &message else {
            panic!("unexpected variant");
        };
        assert_eq!(result, &None);
        let wire = serde_json::to_string(&message).expect("serializes");
        assert!(
            !wire.contains(r#""result""#),
            "absent must stay absent: {wire}"
        );
    }

    #[test]
    fn reattach_round_trips() {
        // Token present.
        let raw = r#"{"type":"reattach","previous_worker_id":"abc-123","reattach_token":"tok-1"}"#;
        let message: Message = serde_json::from_str(raw).expect("reattach should deserialize");
        match &message {
            Message::Reattach {
                previous_worker_id,
                reattach_token,
            } => {
                assert_eq!(previous_worker_id, "abc-123");
                assert_eq!(reattach_token.as_deref(), Some("tok-1"));
            }
            _ => panic!("unexpected message variant"),
        }
        let serialized = serde_json::to_string(&message).expect("serialize");
        assert_eq!(serialized, raw);

        // Token absent (older SDK): still deserializes, token None.
        let raw = r#"{"type":"reattach","previous_worker_id":"abc-123"}"#;
        let message: Message = serde_json::from_str(raw).expect("tokenless reattach deserializes");
        assert!(matches!(
            message,
            Message::Reattach {
                reattach_token: None,
                ..
            }
        ));
    }

    #[test]
    fn worker_registered_token_is_optional_on_the_wire() {
        // Older engines omit the token; SDKs must still parse the frame.
        let raw = r#"{"type":"workerregistered","worker_id":"w-1"}"#;
        let message: Message = serde_json::from_str(raw).expect("should deserialize");
        assert!(matches!(
            message,
            Message::WorkerRegistered {
                reattach_token: None,
                ..
            }
        ));
    }

    #[test]
    fn deserialize_register_function_with_http_invocation() {
        let raw = r#"{
            "type":"registerfunction",
            "id":"external.my_lambda",
            "description":"External Lambda function",
            "invocation":{
                "url":"https://example.com/lambda",
                "timeout_ms":30000,
                "headers":{"x-custom-header":"value"},
                "auth":{"type":"bearer","token_key":"LAMBDA_TOKEN"}
            }
        }"#;
        let message: Message = serde_json::from_str(raw).expect("message should deserialize");

        match message {
            Message::RegisterFunction {
                id,
                description,
                invocation,
                ..
            } => {
                assert_eq!(id, "external.my_lambda");
                assert_eq!(description.as_deref(), Some("External Lambda function"));

                let HttpInvocationRef {
                    url,
                    method,
                    timeout_ms,
                    headers,
                    auth,
                } = invocation.expect("invocation should be present");

                assert_eq!(url, "https://example.com/lambda");
                assert!(matches!(method, HttpMethod::Post));
                assert_eq!(timeout_ms, Some(30000));
                assert_eq!(
                    headers.get("x-custom-header").map(String::as_str),
                    Some("value")
                );
                match auth {
                    Some(HttpAuthConfig::Bearer { token_key }) => {
                        assert_eq!(token_key, "LAMBDA_TOKEN");
                    }
                    _ => panic!("unexpected auth variant"),
                }
            }
            _ => panic!("unexpected message variant"),
        }
    }

    #[test]
    fn deserialize_invoke_function_with_enqueue_action() {
        let raw = r#"{
            "type": "invokefunction",
            "invocation_id": null,
            "function_id": "payment.process",
            "data": {"amount": 100},
            "action": {"type": "enqueue", "queue": "payment"}
        }"#;
        let message: Message = serde_json::from_str(raw).expect("message should deserialize");

        match message {
            Message::InvokeFunction {
                function_id,
                action,
                ..
            } => {
                assert_eq!(function_id, "payment.process");
                match action {
                    Some(CallAction::Enqueue { queue }) => {
                        assert_eq!(queue, "payment");
                    }
                    other => panic!("expected Enqueue action, got {other:?}"),
                }
            }
            _ => panic!("unexpected message variant"),
        }
    }

    #[test]
    fn deserialize_invoke_function_with_void_action() {
        let raw = r#"{
            "type": "invokefunction",
            "invocation_id": null,
            "function_id": "audit.log",
            "data": {"event": "login"},
            "action": {"type": "void"}
        }"#;
        let message: Message = serde_json::from_str(raw).expect("message should deserialize");

        match message {
            Message::InvokeFunction {
                function_id,
                action,
                ..
            } => {
                assert_eq!(function_id, "audit.log");
                assert!(
                    matches!(action, Some(CallAction::Void)),
                    "expected Void action, got {action:?}"
                );
            }
            _ => panic!("unexpected message variant"),
        }
    }

    #[test]
    fn deserialize_invoke_function_without_action() {
        let raw = r#"{
            "type": "invokefunction",
            "invocation_id": null,
            "function_id": "sync.call",
            "data": {}
        }"#;
        let message: Message = serde_json::from_str(raw).expect("message should deserialize");

        match message {
            Message::InvokeFunction {
                function_id,
                action,
                ..
            } => {
                assert_eq!(function_id, "sync.call");
                assert!(action.is_none(), "expected no action, got {action:?}");
            }
            _ => panic!("unexpected message variant"),
        }
    }

    #[test]
    fn serialize_invoke_function_without_action_omits_field() {
        let msg = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: None,
            function_id: "test.fn".to_string(),
            data: serde_json::json!({}),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        };
        let json = serde_json::to_string(&msg).expect("message should serialize");

        assert!(
            !json.contains("\"action\""),
            "action field should be omitted when None, got: {json}"
        );
        assert!(
            !json.contains("\"traceparent\""),
            "traceparent field should be omitted when None, got: {json}"
        );
        assert!(
            !json.contains("\"baggage\""),
            "baggage field should be omitted when None, got: {json}"
        );
        assert!(
            !json.contains("\"metadata\""),
            "metadata field should be omitted when None, got: {json}"
        );
    }

    #[test]
    fn invoke_function_metadata_roundtrips_and_is_backward_compatible() {
        // Present: metadata survives a serialize → deserialize round-trip.
        let msg = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: None,
            function_id: "test.fn".to_string(),
            data: serde_json::json!({ "k": 1 }),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: Some(std::sync::Arc::new(
                serde_json::json!({ "session_id": "s_1" }),
            )),
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        };
        let json = serde_json::to_string(&msg).expect("serialize");
        assert!(json.contains("\"metadata\""));
        match serde_json::from_str::<Message>(&json).expect("deserialize") {
            Message::InvokeFunction { metadata, data, .. } => {
                assert_eq!(
                    metadata.as_deref(),
                    Some(&serde_json::json!({ "session_id": "s_1" }))
                );
                // Payload is untouched — metadata is not folded into `data`.
                assert_eq!(data, serde_json::json!({ "k": 1 }));
            }
            _ => panic!("expected InvokeFunction"),
        }

        // Backward compatible: a payload from an older peer that omits the
        // field deserializes to `metadata: None`.
        let legacy =
            r#"{"type":"invokefunction","invocation_id":null,"function_id":"f","data":{}}"#;
        match serde_json::from_str::<Message>(legacy).expect("deserialize legacy") {
            Message::InvokeFunction { metadata, .. } => assert_eq!(metadata, None),
            _ => panic!("expected InvokeFunction"),
        }
    }

    #[test]
    fn effective_namespace_defaults_when_absent() {
        assert_eq!(effective_namespace(&None), DEFAULT_NAMESPACE);
        assert_eq!(effective_namespace(&Some("orders".to_string())), "orders");
    }

    #[test]
    fn invoke_function_serializes_namespace_when_set() {
        let msg = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: None,
            function_id: "state::get".into(),
            data: serde_json::json!({}),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: Some("orders".into()),
            caller: None,
            observe_depth: None,
            activation: None,
        };
        let s = serde_json::to_string(&msg).unwrap();
        assert!(s.contains(r#""namespace":"orders""#));
    }

    #[test]
    fn invoke_function_omits_namespace_when_absent_and_parses_legacy() {
        // legacy wire (sem namespace) continua parseando
        let json = r#"{"type":"invokefunction","invocation_id":null,"function_id":"state::get","data":{}}"#;
        let msg: Message = serde_json::from_str(json).unwrap();
        match msg {
            Message::InvokeFunction { namespace, .. } => assert!(namespace.is_none()),
            _ => panic!("expected InvokeFunction"),
        }
    }

    #[test]
    fn registration_rejected_roundtrip() {
        let worker_conflict = Message::RegistrationRejected {
            publication_id: None,
            code: "WORKER_NAMESPACE_CONFLICT".into(),
            namespace: "orders".into(),
            worker_name: Some("state".into()),
            function_id: None,
            owner_worker_id: "abc".into(),
        };
        let worker_json = serde_json::to_value(&worker_conflict).unwrap();
        assert_eq!(worker_json["worker_name"], "state");
        assert!(worker_json.get("function_id").is_none());
        let back: Message = serde_json::from_value(worker_json).unwrap();
        assert!(matches!(back, Message::RegistrationRejected { .. }));

        let function_conflict = Message::RegistrationRejected {
            publication_id: None,
            code: "FUNCTION_NAMESPACE_CONFLICT".into(),
            namespace: "orders".into(),
            worker_name: None,
            function_id: Some("state::get".into()),
            owner_worker_id: "abc".into(),
        };
        let function_json = serde_json::to_value(&function_conflict).unwrap();
        assert_eq!(function_json["function_id"], "state::get");
        assert!(function_json.get("worker_name").is_none());
        let back: Message = serde_json::from_value(function_json).unwrap();
        assert!(matches!(back, Message::RegistrationRejected { .. }));
    }

    // ── observe (0.25) wire compatibility ─────────────────────────────────

    use super::{
        Activation, Caller, Capture, ErrorBody, InvocationStatus, ObserveDescriptor, ObservedItem,
        ObserverState, ParentCaller, RawJson, default_capture,
    };
    use serde_json::{Value, json};

    /// Keys observe adds to existing variants. None of them may appear on the
    /// wire unless set.
    const NEW_KEYS: [&str; 10] = [
        "observe",
        "args_format",
        "private",
        "observable",
        "caller",
        "observe_depth",
        "activation",
        "features",
        "matched",
        "delivered",
    ];

    fn assert_no_new_keys(msg: &Message) {
        let wire = serde_json::to_value(msg).expect("serialize");
        for key in NEW_KEYS {
            assert!(
                wire.get(key).is_none(),
                "`{key}` must not be sent unset: {wire}"
            );
        }
    }

    #[test]
    fn pre_025_frames_decode_without_the_new_fields() {
        let invoke: Message = serde_json::from_str(
            r#"{"type":"invokefunction","invocation_id":"8d3c6f9e-0f4b-4e6a-9c1d-2b3a4c5d6e7f","function_id":"orders::create","data":{"sku":"A-1"},"traceparent":"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"}"#,
        )
        .expect("old invokefunction decodes");
        let Message::InvokeFunction {
            caller,
            observe_depth,
            activation,
            ..
        } = invoke
        else {
            panic!("expected InvokeFunction");
        };
        assert!(caller.is_none() && observe_depth.is_none() && activation.is_none());

        // The oldest SDKs send neither format.
        let register: Message =
            serde_json::from_str(r#"{"type":"registerfunction","id":"orders::create"}"#)
                .expect("old registerfunction decodes");
        let Message::RegisterFunction {
            observe,
            request_format,
            response_format,
            args_format,
            private,
            observable,
            ..
        } = register
        else {
            panic!("expected RegisterFunction");
        };
        assert!(observe.is_none() && request_format.is_none() && response_format.is_none());
        assert!(args_format.is_none() && !private && observable);

        let registered: Message = serde_json::from_str(
            r#"{"type":"workerregistered","worker_id":"w-1","reattach_token":"t-1"}"#,
        )
        .expect("old workerregistered decodes");
        let Message::WorkerRegistered { features, .. } = registered else {
            panic!("expected WorkerRegistered");
        };
        assert!(features.is_empty());
    }

    #[test]
    fn default_new_fields_put_no_new_keys_on_the_wire() {
        assert_no_new_keys(&Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: Some(uuid::Uuid::new_v4()),
            function_id: "orders::create".into(),
            data: json!({ "sku": "A-1" }),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        });
        assert_no_new_keys(&Message::RegisterFunction {
            publication_id: None,
            id: "orders::create".into(),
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
        });
        assert_no_new_keys(&Message::InvocationResult {
            invocation_id: uuid::Uuid::new_v4(),
            function_id: "orders::create".into(),
            result: Some(json!({ "id": 1 })),
            error: None,
            traceparent: None,
            baggage: None,
            matched: None,
            delivered: false,
        });
        assert_no_new_keys(&Message::WorkerRegistered {
            worker_id: "w-1".into(),
            reattach_token: Some("t-1".into()),
            features: Vec::new(),
        });
    }

    #[test]
    fn an_absent_invocation_id_stays_absent_and_a_present_one_is_sent() {
        let void = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: None,
            function_id: "audit::log".into(),
            data: json!({}),
            traceparent: None,
            baggage: None,
            action: Some(CallAction::Void),
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        };
        let wire = serde_json::to_value(&void).unwrap();
        assert!(wire.get("invocation_id").is_none(), "{wire}");

        let id = uuid::Uuid::new_v4();
        let Message::InvokeFunction { data, .. } = void else {
            unreachable!()
        };
        let call = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: Some(id),
            function_id: "audit::log".into(),
            data,
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: None,
            observe_depth: None,
            activation: None,
        };
        let wire = serde_json::to_value(&call).unwrap();
        assert_eq!(wire["invocation_id"], json!(id.to_string()));
    }

    #[test]
    fn invoke_function_observe_fields_round_trip() {
        let msg = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: Some(uuid::Uuid::new_v4()),
            function_id: "alerts::payment-failed".into(),
            data: json!({}),
            traceparent: None,
            baggage: None,
            action: None,
            metadata: None,
            namespace: None,
            caller: Some(Box::new(Caller {
                worker_name: Some("iii-engine".into()),
                function_id: Some("payments::charge".into()),
                ..Caller::default()
            })),
            observe_depth: Some(1),
            activation: Some(Activation {
                observer_id: "o-1".into(),
                activation_id: Some("a-1".into()),
            }),
        };
        let wire = serde_json::to_value(&msg).unwrap();
        assert_eq!(
            wire["caller"],
            json!({ "worker_name": "iii-engine", "function_id": "payments::charge" })
        );
        assert_eq!(wire["observe_depth"], json!(1));
        assert_eq!(
            wire["activation"],
            json!({ "observer_id": "o-1", "activation_id": "a-1" })
        );
        let back: Message = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), wire);
    }

    #[test]
    fn observe_source_defaults_follow_contract_d1() {
        let msg: Message = serde_json::from_value(json!({
            "type": "observe",
            "id": "o-1",
            "source": { "function_id": "orders::archive" },
            "target": { "function_id": "search::reindex-order" }
        }))
        .unwrap();
        let Message::Observe {
            source,
            target,
            metadata,
            max_fires,
            expires_in_ms,
            max_in_flight,
            ..
        } = msg
        else {
            panic!("expected Observe");
        };
        assert_eq!(source.capture(), default_capture());
        assert_eq!(
            source.capture(),
            vec![Capture::Input, Capture::Output, Capture::Caller],
            "decision 62: no `metadata` unless asked for"
        );
        assert!(!source.raw_input);
        let encoded = serde_json::to_value(&source).unwrap();
        assert!(
            encoded.get("on").is_none() && encoded.get("deliver").is_none(),
            "{encoded}"
        );
        assert!(source.namespace.is_none() && source.args.is_none() && source.filters.is_none());
        assert!(target.namespace.is_none());
        assert!(
            metadata.is_none()
                && max_fires.is_none()
                && expires_in_ms.is_none()
                && max_in_flight.is_none()
        );
    }

    /// The 0.25 `observe` object: `auto` or no delivery is supported, `allow`
    /// defaults to `true`, and the keys the engine ignores survive a round
    /// trip.
    #[test]
    fn the_025_observe_object_is_decoded() {
        let empty = ObserveDescriptor::default();
        assert!(empty.is_supported() && empty.allow());
        assert_eq!(serde_json::to_value(&empty).unwrap(), json!({}));

        let refused: ObserveDescriptor =
            serde_json::from_value(json!({ "delivery": "auto", "allow": false })).unwrap();
        assert!(refused.is_supported() && !refused.allow());

        for delivery in ["owner", "broadcast"] {
            let descriptor: ObserveDescriptor =
                serde_json::from_value(json!({ "delivery": delivery })).unwrap();
            assert!(!descriptor.is_supported(), "{delivery}");
        }

        let wire = json!({ "delivery": "owner", "args_format": { "type": "object" } });
        let descriptor: ObserveDescriptor = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(descriptor.ignored.len(), 1);
        assert_eq!(serde_json::to_value(&descriptor).unwrap(), wire);
    }

    /// `private: false`, `observable: true`, an absent `matched` and
    /// `delivered: false` are the defaults: left out on the wire, and `null`
    /// reads as the default.
    #[test]
    fn function_options_and_routed_answers_default_when_absent_or_null() {
        let register: Message = serde_json::from_value(json!({
            "type": "registerfunction", "id": "vault::read",
            "args_format": null, "private": null, "observable": null
        }))
        .unwrap();
        let Message::RegisterFunction {
            args_format,
            private,
            observable,
            ..
        } = &register
        else {
            panic!("expected RegisterFunction");
        };
        assert!(args_format.is_none() && !private && *observable);
        assert_no_new_keys(&register);

        let id = "8d3c6f9e-0f4b-4e6a-9c1d-2b3a4c5d6e7f";
        let answer = |fields: Value| -> (Option<Vec<String>>, bool) {
            let mut frame = json!({
                "type": "invocationresult", "invocation_id": id,
                "function_id": "orders::create", "result": 1
            });
            frame
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let message: Message =
                serde_json::from_value(frame).expect("a malformed field does not cost the result");
            let Message::InvocationResult {
                matched, delivered, ..
            } = message
            else {
                panic!("expected InvocationResult");
            };
            (matched, delivered)
        };
        let ids = |ids: &[&str]| Some(ids.iter().map(|id| id.to_string()).collect::<Vec<_>>());
        // Not narrowed: absent, or `null`.
        assert_eq!(answer(json!({})), (None, false));
        assert_eq!(
            answer(json!({ "matched": null, "delivered": null })),
            (None, false)
        );
        // Narrowed: the string ids, possibly none; a malformed list is none.
        assert_eq!(
            answer(json!({ "matched": ["o-1", 7, null, "o-2"] })),
            (ids(&["o-1", "o-2"]), false),
            "a malformed id is skipped"
        );
        assert_eq!(answer(json!({ "matched": [] })), (ids(&[]), false));
        assert_eq!(answer(json!({ "matched": "o-1" })), (ids(&[]), false));
        // Delivered by the host: only `true`.
        assert_eq!(answer(json!({ "delivered": true })), (None, true));
        assert_eq!(answer(json!({ "delivered": "yes" })), (None, false));
        assert_eq!(answer(json!({ "delivered": 1 })), (None, false));
        // An empty list is sent; an absent one and `false` are not.
        let wire = serde_json::to_value(Message::InvocationResult {
            invocation_id: uuid::Uuid::parse_str(id).unwrap(),
            function_id: "orders::create".into(),
            result: Some(json!(1)),
            error: None,
            traceparent: None,
            baggage: None,
            matched: Some(Vec::new()),
            delivered: false,
        })
        .unwrap();
        assert_eq!(wire["matched"], json!([]));
        assert!(wire.get("delivered").is_none());
    }

    /// A value added by a newer peer decodes as `Unknown`, keeps its spelling
    /// on re-encode, and does not take the rest of the frame down with it.
    #[test]
    fn unknown_enum_values_from_a_newer_peer_decode_and_round_trip() {
        let frame = json!({
            "type": "observe",
            "id": "o-1",
            "source": {
                "function_id": "payments::charge",
                "capture": ["input", "timing"],
                "on": "start",
                "deliver": "both"
            },
            "target": { "function_id": "audit::write" }
        });
        let msg: Message = serde_json::from_value(frame.clone()).expect("decodes");
        let Message::Observe { source, .. } = &msg else {
            panic!("expected Observe");
        };
        assert_eq!(
            source.capture.as_deref(),
            Some(&[Capture::Input, Capture::Unknown("timing".into())][..])
        );
        // An older SDK's `on` / `deliver` decode into their own fields (the
        // engine translates them at registration) and re-encode as they
        // arrived; a key `observe` never had is dropped, as before.
        let mut with_extra = frame.clone();
        with_extra["source"]["timing_mode"] = json!("x");
        let msg: Message = serde_json::from_value(with_extra).expect("decodes");
        assert_eq!(serde_json::to_value(&msg).unwrap(), frame);

        let state: Message = serde_json::from_value(
            json!({ "type": "observerstatechanged", "id": "o-1", "state": "paused", "fires": 3 }),
        )
        .unwrap();
        let Message::ObserverStateChanged { state, fires, .. } = state else {
            panic!("expected ObserverStateChanged");
        };
        assert_eq!(state, ObserverState::Unknown("paused".into()));
        assert_eq!(fires, 3);
    }

    #[test]
    fn wire_enums_spell_their_values_in_lowercase() {
        for (value, wire) in [
            (serde_json::to_value(Capture::Metadata).unwrap(), "metadata"),
            (
                serde_json::to_value(ObserverState::Suspended).unwrap(),
                "suspended",
            ),
            (
                serde_json::to_value(InvocationStatus::Error).unwrap(),
                "error",
            ),
        ] {
            assert_eq!(value, json!(wire));
        }
    }

    #[test]
    fn observed_item_keeps_null_apart_from_absent() {
        let msg: Message = serde_json::from_value(json!({
            "type": "invocationsobserved",
            "items": [{
                "function_id": "orders::archive",
                "invocation_id": "i-1",
                "matched": ["o-1"],
                "status": "success",
                "input": null,
                "output": null,
                "started_at_ms": 1,
                "duration_ms": 0.5
            }]
        }))
        .unwrap();
        let Message::InvocationsObserved { items } = &msg else {
            panic!("expected InvocationsObserved");
        };
        let item = &items.items[0];
        assert_eq!(
            item.input.as_ref().map(RawJson::get),
            Some("null"),
            "the function was called with null"
        );
        assert_eq!(
            item.output.as_ref().map(RawJson::get),
            Some("null"),
            "the function returned null"
        );
        assert_eq!(item.error, None);
        assert_eq!(item.metadata, None);
        assert_eq!(item.observe_depth, 0);
        assert_eq!(item.status, InvocationStatus::Success);
        assert!(!item.output_is_input);

        let wire = serde_json::to_value(&msg).unwrap();
        assert_eq!(wire["items"][0]["output"], Value::Null);
        assert!(wire["items"][0].get("error").is_none());
        assert!(wire["items"][0].get("output_is_input").is_none());
    }

    /// An event source's item carries its event once, as `input`, with
    /// `output_is_input`; a value that is not a boolean sets the item aside.
    #[test]
    fn output_is_input_is_read_from_an_item() {
        let item = |flag: Value| {
            json!({
                "function_id": "database::on-row-changed", "invocation_id": "i-1",
                "matched": ["o-1"], "status": "success", "input": { "op": "insert" },
                "output_is_input": flag, "started_at_ms": 1, "duration_ms": 0.5
            })
        };
        let msg: Message = serde_json::from_value(json!({
            "type": "invocationsobserved",
            "items": [item(json!(true)), item(Value::Null), item(json!("yes"))]
        }))
        .unwrap();
        let Message::InvocationsObserved { items } = &msg else {
            panic!("expected InvocationsObserved");
        };
        assert!(items.items[0].output_is_input);
        assert!(!items.items[1].output_is_input, "null reads as false");
        assert_eq!(items.rejected.len(), 1);
        let wire = serde_json::to_value(&msg).unwrap();
        assert_eq!(wire["items"][0]["output_is_input"], json!(true));
        assert!(wire["items"][1].get("output_is_input").is_none());
    }

    #[test]
    fn one_undecodable_item_does_not_drop_the_batch() {
        let msg: Message = serde_json::from_value(json!({
            "type": "invocationsobserved",
            "items": [
                { "function_id": "orders::archive", "matched": ["o-1"], "status": "success",
                  "started_at_ms": 1, "duration_ms": 0.5 },
                { "function_id": "orders::archive", "invocation_id": "i-2", "matched": ["o-1"],
                  "status": "success", "started_at_ms": 2, "duration_ms": 0.5 },
                "not an item",
                { "function_id": "orders::archive", "invocation_id": "i-4", "matched": ["o-1"],
                  "status": "paused", "started_at_ms": 4, "duration_ms": 0.5 }
            ]
        }))
        .expect("the frame decodes");
        let Message::InvocationsObserved { items } = msg else {
            panic!("expected InvocationsObserved");
        };
        assert_eq!(items.items.len(), 2, "the bad items are set aside alone");
        assert_eq!(items.items[0].invocation_id, "i-2");
        assert_eq!(
            items.items[1].status,
            InvocationStatus::Unknown("paused".into()),
            "an unknown status decodes; the engine drops the item"
        );
        assert_eq!(items.rejected.len(), 2);
        assert_eq!(
            items.rejected[0].function_id.as_deref(),
            Some("orders::archive")
        );
        assert!(items.rejected[0].reason.contains("invocation_id"));
        assert_eq!(items.rejected[1].function_id, None);

        let null_items: Message =
            serde_json::from_value(json!({ "type": "invocationsobserved", "items": null }))
                .unwrap();
        let Message::InvocationsObserved { items } = null_items else {
            panic!("expected InvocationsObserved");
        };
        assert!(items.items.is_empty() && items.rejected.is_empty());
    }

    /// A report written as the SDKs write it keeps its payloads as the text
    /// they came in, `null` apart from absent; read through `Message`, the
    /// same frame gives the same values.
    #[test]
    fn a_reports_payloads_stay_the_text_they_came_in() {
        let frame = r#"{"type":"invocationsobserved","items":[{"function_id":"orders::archive","invocation_id":"i-1","matched":["o-1"],"status":"error","input":{"z": 1, "a": [1.50, "\u00e9"]},"output":null,"error":{"code":"E","message":"m"},"started_at_ms":1,"duration_ms":0.5}]}"#;
        let Message::InvocationsObserved { items } = Message::from_frame(frame).unwrap() else {
            panic!("expected InvocationsObserved");
        };
        let item = &items.items[0];
        let text = |part: &Option<RawJson>| part.as_ref().map(|raw| raw.get().to_string());
        assert_eq!(
            text(&item.input).as_deref(),
            Some(r#"{"z": 1, "a": [1.50, "\u00e9"]}"#)
        );
        assert_eq!(text(&item.output).as_deref(), Some("null"));
        assert_eq!(
            text(&item.error).as_deref(),
            Some(r#"{"code":"E","message":"m"}"#)
        );
        assert_eq!(item.metadata, None);

        let Message::InvocationsObserved { items: through } =
            serde_json::from_str::<Message>(frame).unwrap()
        else {
            panic!("expected InvocationsObserved");
        };
        let value = |item: &ObservedItem| item.input.as_ref().and_then(RawJson::to_value);
        assert_eq!(value(&through.items[0]), value(item));
        assert_eq!(value(item), Some(json!({ "z": 1, "a": [1.5, "\u{e9}"] })));
    }

    /// A call and an answer with every field given, as the engine and the Rust
    /// SDK write them. A field added to either has to be added here, and is
    /// then part of every test below.
    fn whole_frames() -> [String; 2] {
        let id = uuid::Uuid::from_u128(0x8d3c6f9e_0f4b_4e6a_9c1d_2b3a4c5d6e7f);
        let call = Message::InvokeFunction {
            fx_context: Some(serde_json::from_value(json!(id)).unwrap()),
            invocation_id: Some(id),
            function_id: "orders::create".into(),
            data: json!({ "sku": "A-1", "qty": [1, 2.5, null] }),
            traceparent: Some("00-ab".into()),
            baggage: Some("k=v".into()),
            action: Some(CallAction::Enqueue { queue: "q".into() }),
            metadata: Some(std::sync::Arc::new(json!({ "t": 1 }))),
            namespace: Some("ns".into()),
            caller: Some(Box::new(Caller {
                worker_name: Some("w".into()),
                function_id: Some("f".into()),
                parent: Some(ParentCaller {
                    worker_id: Some("p".into()),
                    ..ParentCaller::default()
                }),
                ..Caller::default()
            })),
            observe_depth: Some(2),
            activation: Some(Activation {
                observer_id: "o-1".into(),
                activation_id: Some("a-1".into()),
            }),
            publication_id: Some(id),
        };
        let answer = Message::InvocationResult {
            invocation_id: id,
            function_id: "orders::create".into(),
            result: Some(json!({ "id": 7, "lines": [{ "n": 1 }] })),
            error: Some(ErrorBody {
                code: "E".into(),
                message: "m".into(),
                stacktrace: Some("s".into()),
                details: json!({ "at": [1, null] })
                    .as_object()
                    .cloned()
                    .map(Box::new),
            }),
            traceparent: Some("00-ab".into()),
            baggage: Some("k=v".into()),
            matched: Some(vec!["o-1".into(), "o-2".into()]),
            delivered: true,
        };
        [call, answer].map(|message| {
            let frame = serde_json::to_string(&message).unwrap();
            assert_eq!(reads_alike(frame.as_bytes()), Ok(format!("{message:?}")));
            assert!(super::hot_frame(&frame).is_some(), "{frame}");
            frame
        })
    }

    /// Checks that `from_frame` and `from_frame_bytes` make of `frame` what
    /// `Message`'s own decoder does, the same message or the same error, and
    /// so does `PayloadOnce` of a frame it takes, however short. Returns what
    /// that is, in its `Debug` form: it tells `null` from absent and `1` from
    /// `1.0`.
    fn reads_alike(frame: &[u8]) -> Result<String, String> {
        let shown = |read: serde_json::Result<Message>| match read {
            Ok(message) => Ok(format!("{message:?}")),
            Err(error) => Err(error.to_string()),
        };
        let own = shown(serde_json::from_slice(frame));
        assert_eq!(
            shown(Message::from_frame_bytes(frame)),
            own,
            "bytes: {}",
            String::from_utf8_lossy(frame)
        );
        if let Ok(super::PayloadOnce(message)) = serde_json::from_slice(frame) {
            assert_eq!(shown(Ok(message)), own);
        }
        if let Ok(text) = std::str::from_utf8(frame) {
            let own = shown(serde_json::from_str(text));
            assert_eq!(shown(Message::from_frame(text)), own, "text: {text}");
            // `Debug` does not show an `fx_context` or the `details` of an error.
            let sent = |read: serde_json::Result<Message>| read.map(|m| json!(m)).ok();
            assert_eq!(
                sent(Message::from_frame(text)),
                sent(serde_json::from_str(text)),
                "text: {text}"
            );
            if let Ok(super::PayloadOnce(message)) = serde_json::from_str(text) {
                assert_eq!(shown(Ok(message)), own, "text: {text}");
            }
        }
        own
    }

    /// Whether `frame` can be read with its payload decoded once, and isn't
    /// left to `Message`.
    fn is_read_once(frame: &str) -> bool {
        serde_json::from_str::<super::PayloadOnce>(frame).is_ok()
            && serde_json::from_slice::<super::PayloadOnce>(frame.as_bytes()).is_ok()
    }

    /// Calls and answers are decoded once however an SDK orders their fields:
    /// `type` first (Node, browser, Rust) or last (Go, Python).
    #[test]
    fn a_payload_is_decoded_once_wherever_type_is() {
        let [call, answer] = whole_frames();
        let id = "8d3c6f9e-0f4b-4e6a-9c1d-2b3a4c5d6e7f";
        for frame in [
            call.clone(),
            answer.clone(),
            r#"{"type":"invokefunction","function_id":"f","data":null}"#.to_string(),
            r#"{"function_id":"f","data":{"a":1},"type":"invokefunction"}"#.to_string(),
            format!(
                r#"{{"invocation_id":"{id}","function_id":"f","result":[1],"type":"invocationresult"}}"#
            ),
            format!(r#"{{"invocation_id":"{id}","function_id":"f","type":"invocationresult"}}"#),
            r#" { "data" : { "a" : 1 } , "type" : "invokefunction" , "function_id" : "f" } "#
                .to_string(),
            r#"{"type":"invokefunction","function_id":"f","data":{},"a_newer_sdks_field":{"x":1}}"#
                .to_string(),
        ] {
            assert!(is_read_once(&frame), "{frame}");
            reads_alike(frame.as_bytes()).expect(&frame);
        }
        let Message::InvokeFunction { data, caller, .. } = Message::from_frame(&call).unwrap()
        else {
            panic!("expected InvokeFunction");
        };
        assert_eq!(data, json!({ "sku": "A-1", "qty": [1, 2.5, null] }));
        assert_eq!(caller.unwrap().parent.unwrap().worker_id.unwrap(), "p");
        let Message::InvocationResult {
            result, matched, ..
        } = Message::from_frame(&answer).unwrap()
        else {
            panic!("expected InvocationResult");
        };
        assert_eq!(result, Some(json!({ "id": 7, "lines": [{ "n": 1 }] })));
        assert_eq!(matched.unwrap(), ["o-1", "o-2"]);
    }

    /// What a decoder that reads the payload apart could get wrong, each frame
    /// against `Message`'s own decoder.
    #[test]
    fn a_call_and_an_answer_read_as_message_reads_them() {
        let call =
            |field: &str| format!(r#"{{"type":"invokefunction","function_id":"f",{field}}}"#);
        let answer = |field: &str| {
            format!(
                r#"{{"type":"invocationresult","invocation_id":"8d3c6f9e-0f4b-4e6a-9c1d-2b3a4c5d6e7f","function_id":"f",{field}}}"#
            )
        };
        let nested = |levels: usize| format!("{}1{}", "[".repeat(levels), "]".repeat(levels));

        // What each payload reads as, the same in a call and in an answer.
        for (payload, read) in [
            ("null", true),
            (r#""text""#, true),
            (r#"{"a":1,"b":2,"a":3}"#, true),
            (r#"{"\u0061":"\u00e9\ud83d\ude00\n\"","é":"é"}"#, true),
            (r#""\ud83d""#, false),
            ("\"a\nb\"", false),
            ("[0,-0,-0.0,1.0,1e3,0.1,1e-400]", true),
            ("[18446744073709551615,-9223372036854775808]", true),
            ("[18446744073709551616,-9223372036854775809]", true),
            ("123456789012345678901234567890.5", true),
            ("1e400", false),
            ("01", false),
            // The frame is a level too, and the decoder takes 127.
            (&nested(126), true),
            (&nested(127), false),
            (&nested(5000), false),
            ("[1,2", false),
            ("[1,]", false),
            // A key `serde_json` gives a meaning of its own.
            (r#"{"$serde_json::private::RawValue":"[1,2]"}"#, true),
            (r#"{"$serde_json::private::RawValue":5}"#, false),
            (r#"{"$serde_json::private::Number":"5"}"#, true),
        ] {
            for frame in [
                call(&format!(r#""data":{payload}"#)),
                answer(&format!(r#""result":{payload}"#)),
                format!(r#"{{"data":{payload},"function_id":"f","type":"invokefunction"}}"#),
            ] {
                assert_eq!(reads_alike(frame.as_bytes()).is_ok(), read, "{frame}");
                assert_eq!(is_read_once(&frame), read, "{frame}");
            }
        }

        // An escaped key is its name.
        let escaped = call(r#""d\u0061ta":[1]"#);
        assert!(is_read_once(&escaped));
        assert!(
            reads_alike(escaped.as_bytes())
                .unwrap()
                .contains("data: Array [Number(1)]")
        );

        // Fields given twice, missing, or of another message.
        for (frame, read) in [
            (call(r#""data":1,"data":2"#), false),
            (answer(r#""result":1,"result":2"#), false),
            (call(r#""data":1,"type":"invokefunction""#), false),
            (call(r#""data":1,"type":"ping""#), false),
            (call(r#""data":1,"function_id":"g""#), false),
            (call(r#""unknown":1,"data":2,"unknown":3"#), true),
            (call(r#""data":1,"result":2"#), true),
            (call(r#""result":1,"result":2,"data":3"#), true),
            (answer(r#""result":1,"data":2"#), true),
            (answer(r#""data":2"#), true),
            (call(r#""result":2"#), false),
            (answer(r#""delivered":false"#), true),
            (r#"{"type":"ping","data":{"a":1}}"#.to_string(), true),
            (
                r#"{"type":"ping","result":1,"data":{"a":1}}"#.to_string(),
                true,
            ),
            (
                r#"{"type":"unobserve","id":"o-1","data":1}"#.to_string(),
                true,
            ),
            (r#"{"type":"nope","data":1}"#.to_string(), false),
            (r#"{"type":7,"data":1}"#.to_string(), false),
            (r#"{"data":1,"function_id":"f"}"#.to_string(), false),
            (r#"{"type":"invokefunction","data":1}"#.to_string(), false),
            // An unknown field is checked as any other, not skipped.
            (call(r#""data":1,"unknown":1e400"#), false),
            (call(r#""data":1,"unknown":"\ud83d""#), false),
            (
                call(&format!(r#""data":1,"unknown":{}"#, nested(126))),
                true,
            ),
            (
                call(&format!(r#""data":1,"unknown":{}"#, nested(127))),
                false,
            ),
            // Not a frame, or not all of one.
            (format!("{} {{}}", call(r#""data":1"#)), false),
            (format!("\u{feff}{}", call(r#""data":1"#)), false),
            (r#"["ping"]"#.to_string(), true),
            (r#""ping""#.to_string(), false),
            ("{}".to_string(), false),
            ("null".to_string(), false),
            (String::new(), false),
        ] {
            assert_eq!(reads_alike(frame.as_bytes()).is_ok(), read, "{frame}");
        }

        // Each field with a value of every kind.
        for whole in whole_frames().map(|text| serde_json::from_str::<Value>(&text).unwrap()) {
            for key in whole.as_object().unwrap().keys() {
                for value in [
                    json!(null),
                    json!(true),
                    json!(7),
                    json!(-1),
                    json!(1.5),
                    json!("text"),
                    json!([]),
                    json!(["a", 1]),
                    json!({}),
                    json!({ "type": "void", "code": "E", "message": "m", "observer_id": "o" }),
                ] {
                    let mut changed = whole.clone();
                    changed[key] = value;
                    let _ = reads_alike(changed.to_string().as_bytes());
                }
                let mut without = whole.clone();
                without.as_object_mut().unwrap().remove(key);
                let _ = reads_alike(without.to_string().as_bytes());
            }
        }

        // Every place a frame can be cut at, and bytes that are not UTF-8.
        for whole in whole_frames() {
            for end in 0..whole.len() {
                assert!(reads_alike(&whole.as_bytes()[..end]).is_err());
            }
            for at in 0..whole.len() {
                let mut bytes = whole.as_bytes().to_vec();
                bytes[at] = 0xff;
                assert!(reads_alike(&bytes).is_err());
            }
        }
    }

    /// Frames nobody thought of: calls and answers with fields left out,
    /// added, given twice, reordered and damaged, from a fixed seed.
    #[test]
    fn generated_frames_read_as_message_reads_them() {
        use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};

        fn value(rng: &mut StdRng, levels: usize) -> String {
            let leaves = [
                "null",
                "true",
                "false",
                "0",
                "-0",
                "7",
                "-1",
                "1.0",
                "4294967296",
                "18446744073709551616",
                "1e400",
                r#""""#,
                r#""o-1""#,
                r#""\u0064ata""#,
                r#""\ud83d\ude00""#,
                r#""\udc00""#,
                "\"é\"",
                r#""8d3c6f9e-0f4b-4e6a-9c1d-2b3a4c5d6e7f""#,
            ];
            let items = rng.gen_range(0..4);
            match rng.gen_range(0..4) {
                0 if levels > 0 => {
                    let items: Vec<_> = (0..items).map(|_| value(rng, levels - 1)).collect();
                    format!("[{}]", items.join(","))
                }
                1 if levels > 0 => {
                    let items: Vec<_> = (0..items)
                        .map(|_| format!("{}:{}", key(rng), value(rng, levels - 1)))
                        .collect();
                    format!("{{{}}}", items.join(", "))
                }
                _ => leaves.choose(rng).unwrap().to_string(),
            }
        }
        fn key(rng: &mut StdRng) -> &'static str {
            [
                r#""type""#,
                r#""data""#,
                r#""d\u0061ta""#,
                r#""result""#,
                r#""function_id""#,
                r#""invocation_id""#,
                r#""error""#,
                r#""traceparent""#,
                r#""action""#,
                r#""metadata""#,
                r#""namespace""#,
                r#""caller""#,
                r#""observe_depth""#,
                r#""activation""#,
                r#""matched""#,
                r#""delivered""#,
                r#""id""#,
                r#""new""#,
            ]
            .choose(rng)
            .unwrap()
        }

        let wholes = whole_frames().map(|text| {
            let whole: Value = serde_json::from_str(&text).unwrap();
            let fields = whole.as_object().unwrap().iter();
            fields
                .map(|(key, value)| (format!("\"{key}\""), value.to_string()))
                .collect::<Vec<_>>()
        });
        let mut rng = StdRng::seed_from_u64(7);
        let (mut read, mut once, mut refused) = (0, 0, 0);
        for _ in 0..20_000 {
            let mut fields = wholes.choose(&mut rng).unwrap().clone();
            fields.retain(|(key, _)| {
                matches!(
                    &**key,
                    r#""type""# | r#""function_id""# | r#""invocation_id""# | r#""data""#
                ) || rng.gen_bool(0.5)
            });
            for (key, payload) in &mut fields {
                if matches!(&**key, r#""data""# | r#""result""#) {
                    *payload = value(&mut rng, 4);
                }
            }
            for _ in 0..rng.gen_range(0..3) {
                let at = rng.gen_range(0..fields.len());
                match rng.gen_range(0..4) {
                    0 => fields.push((key(&mut rng).to_string(), value(&mut rng, 2))),
                    1 => fields[at].1 = value(&mut rng, 2),
                    2 => fields.push(fields[at].clone()),
                    _ => fields.push((r#""new""#.to_string(), value(&mut rng, 2))),
                }
            }
            fields.shuffle(&mut rng);
            let space = ["", " ", "\n\t"].choose(&mut rng).unwrap();
            let fields: Vec<_> = fields
                .iter()
                .map(|(key, value)| format!("{space}{key}{space}:{space}{value}{space}"))
                .collect();
            let mut frame = format!("{space}{{{}}}{space}", fields.join(",")).into_bytes();
            if rng.gen_bool(0.1) {
                let at = rng.gen_range(0..frame.len());
                match rng.gen_bool(0.5) {
                    true => frame.truncate(at),
                    false => frame[at] = rng.r#gen(),
                }
            }
            match reads_alike(&frame) {
                Ok(_) => read += 1,
                Err(_) => refused += 1,
            }
            once += usize::from(std::str::from_utf8(&frame).is_ok_and(is_read_once));
        }
        // The frames are neither all good nor all bad, and most good ones are
        // read once.
        assert!(
            read > 5_000 && refused > 5_000,
            "{read} read, {refused} refused"
        );
        assert!(once * 10 > read * 9, "{once} of {read} read once");
    }

    /// `Message::from_frame` reads every frame as `Message` does: the same
    /// items, field by field and payload by payload value, the same rejected
    /// items, the same errors.
    #[test]
    fn a_frame_reads_alike_through_from_frame() {
        // Over a valid item: a field given here is given twice, and its last
        // value counts.
        let with = |field: &str| {
            format!(
                r#"{{"function_id":"f","invocation_id":"i-9","status":"success","started_at_ms":5,"duration_ms":0.5,{field}}}"#
            )
        };
        let mut items = vec![
            r#"{"function_id":"f","namespace":"ns","invocation_id":"i-1","matched":["o-1","o-2"],"status":"success","input":{"n":1,"_caller_worker_id":"w"},"output":[1,2.5,null],"error":null,"caller":{"worker_name":"w","worker_name":"x"},"metadata":{"t":1},"started_at_ms":5,"duration_ms":1,"observe_depth":2,"traceparent":"00-ab","baggage":"k=v","output_is_input":false,"unknown":{"x":[1]}}"#.to_string(),
            r#"{"function_id":"f","invocation_id":"i-2","\u006fbserve_depth":3,"status":"error","started_at_ms":5,"duration_ms":0.5,"matched":null,"output_is_input":null,"traceparent":null}"#.to_string(),
            r#"{"function_id":"f","invocation_id":"i-3","status":"paused","started_at_ms":5,"duration_ms":0.5}"#.to_string(),
            r#""not an item""#.to_string(),
            "[1]".to_string(),
            r#"{"invocation_id":"i-4"}"#.to_string(),
            r#"{"function_id":7}"#.to_string(),
            r#"{"function_id":"f","status":"success","started_at_ms":5,"duration_ms":0.5}"#.to_string(),
        ];
        items.extend(
            [
                r#""namespace":7"#,
                r#""invocation_id":"i-10""#,
                r#""matched":[1]"#,
                r#""matched":"o-1""#,
                r#""status":7"#,
                r#""caller":"w""#,
                r#""started_at_ms":1.5"#,
                r#""started_at_ms":-1"#,
                r#""duration_ms":"1""#,
                r#""observe_depth":4294967296"#,
                r#""observe_depth":1.0"#,
                r#""traceparent":1"#,
                r#""baggage":false"#,
                r#""output_is_input":"yes""#,
                r#""output_is_input":true,"input":{"op":"insert"}"#,
            ]
            .map(with),
        );
        let items = format!("[{}]", items.join(","));
        let frames = [
            format!(r#"{{"type":"invocationsobserved","items":{items}}}"#),
            format!(r#"{{"items":{items},"type":"invocationsobserved"}}"#),
            r#"{"type":"invocationsobserved","items":null}"#.to_string(),
            r#"{"type":"invocationsobserved","items":"nope"}"#.to_string(),
            r#"{"type":"invocationsobserved","items":{"a":1}}"#.to_string(),
            r#"{"type":"invocationsobserved"}"#.to_string(),
            r#"{"type":"invocationsobserved","extra":{"x":[1]},"items":[]}"#.to_string(),
            r#"{"type":"invocationsobserved","items":[],"items":[]}"#.to_string(),
            r#"{"type":"invocationsobserved","type":"invocationsobserved","items":[]}"#.to_string(),
            r#"{"type":"invocationsobserved","items":[{"function_id":"f"}"#.to_string(),
            r#"{"type":"invocationsobserved","items":[]} trailing"#.to_string(),
            r#"{"type":"invocationsobservedx","items":[]}"#.to_string(),
            r#"{"type":"unobserve","id":"o-1"}"#.to_string(),
        ];
        for frame in &frames {
            match (
                Message::from_frame(frame),
                serde_json::from_str::<Message>(frame),
            ) {
                (Ok(fast), Ok(slow)) => {
                    assert_eq!(
                        serde_json::to_value(&fast).unwrap(),
                        serde_json::to_value(&slow).unwrap(),
                        "{frame}"
                    );
                    if let (
                        Message::InvocationsObserved { items: fast },
                        Message::InvocationsObserved { items: slow },
                    ) = (&fast, &slow)
                    {
                        assert_eq!(fast.rejected, slow.rejected, "{frame}");
                    }
                }
                (Err(fast), Err(slow)) => assert_eq!(fast.to_string(), slow.to_string(), "{frame}"),
                (fast, slow) => panic!("{frame}: {fast:?} / {slow:?}"),
            }
        }
        let Message::InvocationsObserved { items } = Message::from_frame(&frames[0]).unwrap()
        else {
            panic!("expected InvocationsObserved");
        };
        assert_eq!((items.items.len(), items.rejected.len()), (5, 18));
        assert_eq!(
            items.items[1].observe_depth, 3,
            "an escaped key reads as its name"
        );
        assert_eq!(
            items.items[3].invocation_id, "i-10",
            "the last value counts"
        );
        assert!(items.items[4].output_is_input);
        // The binary path reads it alike.
        let Message::InvocationsObserved { items: binary } =
            Message::from_frame_bytes(frames[0].as_bytes()).unwrap()
        else {
            panic!("expected InvocationsObserved");
        };
        assert_eq!(binary, items);
    }

    /// The one-pass decoder of a call's frames gives what `Message` gives:
    /// every field, every leniency and every error, whatever order the SDK
    /// writes the keys in.
    #[test]
    fn a_call_frame_reads_alike_through_from_frame() {
        const ID: &str = "7b0c0a1e-6b0a-4b8e-9c55-0f6d2f1f3a10";
        let invoke = |fields: &str| {
            format!(r#"{{"type":"invokefunction","function_id":"f","data":{{"n":1}},{fields}}}"#)
        };
        let result = |fields: &str| {
            format!(
                r#"{{"type":"invocationresult","invocation_id":"{ID}","function_id":"f",{fields}}}"#
            )
        };
        let deep = format!("{}1{}", "[".repeat(126), "]".repeat(126));
        let mut frames = vec![
            r#"{"type":"invokefunction","function_id":"f","data":null}"#.to_string(),
            // Python writes `type` last, Go sorts the keys.
            format!(
                r#"{{"invocation_id":"{ID}","data":[1,2.5],"function_id":"f","type":"invokefunction"}}"#
            ),
            format!(
                r#"{{"function_id":"f","invocation_id":"{ID}","result":{{"a":1}},"type":"invocationresult"}}"#
            ),
            r#" { "type" : "invokefunction" , "function_id" : "f" , "data" : 1 } "#.to_string(),
            r#"{"\u0074ype":"invokefunction","function_id":"f","data":1}"#.to_string(),
            r#"{"type":"invoke\u0066unction","function_id":"f","data":1}"#.to_string(),
            // Refused, or read by position.
            r#"{"type":"invokefunction","data":1}"#.to_string(),
            r#"{"type":"invokefunction","function_id":"f"}"#.to_string(),
            r#"{"type":"invokefunction","function_id":"f","data":1"#.to_string(),
            r#"{"type":"invokefunction","function_id":"f","data":1} trailing"#.to_string(),
            r#"{"type":"invokefunction","type":"invokefunction","function_id":"f","data":1}"#
                .to_string(),
            r#"{"function_id":"f","data":1}"#.to_string(),
            r#"{"type":7,"function_id":"f","data":1}"#.to_string(),
            r#"{"type":"nope","function_id":"f","data":1}"#.to_string(),
            r#"["ping"]"#.to_string(),
            "null".to_string(),
            String::new(),
        ];
        frames.extend(
            [
                format!(r#""invocation_id":"{ID}""#).as_str(),
                r#""invocation_id":null"#,
                r#""invocation_id":"nope""#,
                r#""function_id":"g""#,
                r#""data":{"again":true}"#,
                r#""traceparent":"00-ab","baggage":"k=v""#,
                r#""traceparent":null,"baggage":null"#,
                r#""traceparent":7"#,
                r#""action":{"type":"void"}"#,
                r#""action":{"type":"enqueue","queue":"q"}"#,
                r#""action":{"type":"nope"}"#,
                r#""action":null"#,
                r#""metadata":{"b":1,"a":2,"a":3}"#,
                r#""metadata":null"#,
                r#""namespace":"ns""#,
                r#""namespace":7"#,
                r#""caller":{"worker_name":"w","function_id":"g"}"#,
                r#""caller":"w""#,
                r#""caller":null"#,
                r#""observe_depth":3"#,
                r#""observe_depth":-1"#,
                r#""observe_depth":1.0"#,
                r#""activation":{"observer_id":"o-1"}"#,
                r#""activation":7"#,
                format!(r#""publication_id":"{ID}""#).as_str(),
                r#""publication_id":null"#,
                r#""publication_id":"7B0C0A1E-6B0A-4B8E-9C55-0F6D2F1F3A10""#,
                r#""fx_context":null"#,
                r#""fx_context":"nope""#,
                r#""unknown":{"x":[1]}"#,
                // Values serde_json refuses to decode but would skip.
                r#""unknown":1e999"#,
                r#""unknown":"\ud800""#,
                format!(r#""metadata":{deep}"#).as_str(),
                format!(r#""metadata":[{deep}]"#).as_str(),
                format!(r#""unknown":[{deep}]"#).as_str(),
            ]
            .map(invoke),
        );
        frames.extend(
            [
                r#""result":null"#,
                r#""result":{"z":1,"a":18446744073709551615,"b":18446744073709551616}"#,
                r#""result":1e999"#,
                r#""result":1,"result":2"#,
                r#""error":{"code":"E","message":"m","details":{"k":1},"extra":1}"#,
                r#""error":{"code":"E"}"#,
                r#""error":null"#,
                r#""matched":null"#,
                r#""matched":["o-1",7,"o-2"]"#,
                r#""matched":"o-1""#,
                r#""delivered":true"#,
                r#""delivered":"yes""#,
                r#""delivered":null"#,
                r#""unknown":"\ud800""#,
            ]
            .map(result),
        );
        let mut one_pass = 0;
        for frame in &frames {
            one_pass += usize::from(super::hot_frame(frame).is_some());
            let slow = serde_json::from_str::<Message>(frame);
            for fast in [
                Message::from_frame(frame),
                Message::from_frame_bytes(frame.as_bytes()),
            ] {
                match (fast, &slow) {
                    (Ok(fast), Ok(slow)) => {
                        assert_eq!(format!("{fast:?}"), format!("{slow:?}"), "{frame}");
                    }
                    (Err(fast), Err(slow)) => {
                        assert_eq!(fast.to_string(), slow.to_string(), "{frame}");
                    }
                    (fast, slow) => panic!("{frame}: {fast:?} / {slow:?}"),
                }
            }
        }
        assert!(one_pass > 25, "only {one_pass} frames took the one pass");
        // Not UTF-8: refused as `Message` refuses it.
        let bytes = b"{\"type\":\"invokefunction\",\"function_id\":\"\xff\",\"data\":1}";
        assert_eq!(
            Message::from_frame_bytes(bytes).unwrap_err().to_string(),
            serde_json::from_slice::<Message>(bytes)
                .unwrap_err()
                .to_string()
        );
    }

    #[test]
    fn caller_parent_is_one_level_only() {
        let caller: Caller = serde_json::from_value(json!({
            "worker_name": "database",
            "function_id": "database::execute",
            "parent": {
                "worker_name": "billing",
                "function_id": "billing::close-invoice",
                "parent": { "worker_name": "checkout" }
            }
        }))
        .unwrap();
        let parent = caller.parent.as_ref().expect("one level kept");
        assert_eq!(parent.worker_name.as_deref(), Some("billing"));
        let wire = serde_json::to_value(&caller).unwrap();
        assert!(wire["parent"].get("parent").is_none(), "{wire}");
    }

    #[test]
    fn engine_advertises_fx_context_function_policy_and_publication() {
        assert_eq!(
            super::engine_features(),
            vec![
                "observe.v1".to_string(),
                "observe.v2".to_string(),
                "observe.capture".to_string(),
                "local-dispatch.v1".to_string(),
                "fx.context.v1".to_string(),
                "fx.function-policy.v1".to_string(),
                "fx.publication.v1".to_string(),
            ]
        );
        assert_eq!(super::FEATURE_OBSERVE_CAPTURE, "observe.capture");
    }

    #[test]
    fn an_observer_view_carries_fires_on_and_on_only_when_set() {
        let view = super::ObserverView {
            id: "o-1".to_string(),
            args: json!({}),
            filters: json!({}),
            target: "sink::x".to_string(),
            capture: vec![super::Capture::Error],
            fires_on: vec!["error".to_string()],
            on: None,
            worker: None,
            agent: None,
        };
        let wire = serde_json::to_value(&view).unwrap();
        assert_eq!(wire["fires_on"], json!(["error"]), "{wire}");
        assert!(wire.get("fires").is_none(), "{wire}");
        assert!(wire.get("on").is_none(), "{wire}");
        let legacy = super::ObserverView {
            on: Some("error".to_string()),
            ..view
        };
        let wire = serde_json::to_value(&legacy).unwrap();
        assert_eq!(wire["on"], "error", "{wire}");
        assert_eq!(wire["fires_on"], json!(["error"]), "{wire}");
        assert!(wire.get("fires").is_none(), "{wire}");
    }

    #[test]
    fn features_are_read_leniently() {
        #[derive(serde::Deserialize)]
        struct Payload {
            #[serde(default, deserialize_with = "super::deserialize_features")]
            features: Vec<String>,
        }
        let read = |v: Value| serde_json::from_value::<Payload>(v).unwrap().features;
        assert_eq!(
            read(json!({ "features": ["observe.v1", "local-dispatch.v1"] })),
            vec!["observe.v1", "local-dispatch.v1"]
        );
        assert_eq!(
            read(json!({ "features": ["observe.v1", 7, null] })),
            vec!["observe.v1"]
        );
        assert!(read(json!({ "features": "observe.v1" })).is_empty());
        assert!(read(json!({ "features": null })).is_empty());
        assert!(read(json!({})).is_empty());
    }

    /// An encoded `invokefunction` frame is the message the engine would
    /// write for the same fields.
    #[test]
    fn an_invoke_frame_is_the_invokefunction_message() {
        use super::{Activation, Caller, invoke_frame};
        use crate::invocation::encoded::EncodedJson;
        use serde_json::{Value, json};

        let data = json!({ "observer_id": "o-1", "input": { "k": [1, "\"two\""] } });
        let caller = Caller {
            worker_name: Some("iii-engine".to_string()),
            function_id: Some("orders::create".to_string()),
            ..Caller::default()
        };
        let activation = Activation {
            observer_id: "o-1".to_string(),
            activation_id: Some("a-1".to_string()),
        };
        let invocation_id = uuid::Uuid::new_v4();
        let metadata = json!({ "tenant": "t" });
        let message = Message::InvokeFunction {
            publication_id: None,
            fx_context: None,
            invocation_id: Some(invocation_id),
            function_id: "audit::record".to_string(),
            data: data.clone(),
            traceparent: Some(
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_string(),
            ),
            baggage: Some("k=v".to_string()),
            action: None,
            metadata: Some(std::sync::Arc::new(metadata.clone())),
            namespace: None,
            caller: Some(Box::new(caller.clone())),
            observe_depth: Some(2),
            activation: Some(activation.clone()),
        };
        let frame = invoke_frame(
            Some(invocation_id),
            "audit::record",
            EncodedJson::of(&data),
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
            Some("k=v"),
            Some(&metadata),
            Some(&caller),
            Some(2),
            Some(&activation),
        )
        .unwrap()
        .into_text();
        assert_eq!(
            serde_json::from_str::<Value>(&frame).unwrap(),
            serde_json::to_value(&message).unwrap()
        );
        assert!(matches!(
            serde_json::from_str::<Message>(&frame).unwrap(),
            Message::InvokeFunction { data: decoded, .. } if decoded == data
        ));

        // The optional fields absent, as on a worker without `observe.v1`.
        let bare = invoke_frame(
            None,
            "f",
            EncodedJson::of(&Value::Null),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap()
        .into_text();
        assert_eq!(
            serde_json::from_str::<Value>(&bare).unwrap(),
            json!({ "type": "invokefunction", "function_id": "f", "data": null })
        );
    }

    #[test]
    fn fx_context_frames_agree_with_the_shared_wire_cases() {
        use crate::invocation::encoded::EncodedJson;
        let cases: Value = serde_json::from_str(include_str!(
            "../../sdk/fixtures/fx/invocation-context-cases.json"
        ))
        .unwrap();
        for case in cases["deliveries"].as_array().unwrap() {
            let wire = &case["frame"];
            let message: Message = serde_json::from_value(wire.clone()).unwrap();
            let Message::InvokeFunction {
                invocation_id,
                function_id,
                data,
                fx_context,
                ..
            } = &message
            else {
                unreachable!()
            };
            let encoded = super::invoke_frame_with_fx(
                *invocation_id,
                function_id,
                EncodedJson::of(data),
                None,
                None,
                None,
                None,
                None,
                None,
                *fx_context,
                None,
            )
            .unwrap()
            .into_text();
            assert_eq!(serde_json::from_str::<Value>(&encoded).unwrap(), *wire);
            assert_eq!(serde_json::to_value(&message).unwrap(), *wire);
        }
    }

    fn publication_frames() -> Vec<Value> {
        let cases: Value =
            serde_json::from_str(include_str!("../../sdk/fixtures/fx/publication-v1.json"))
                .unwrap();
        assert_eq!(cases["feature"], super::FEATURE_FX_PUBLICATION_V1);
        let mut frames = vec![
            cases["register_a"].clone(),
            cases["register_b"].clone(),
            cases["accepted_b"].clone(),
            cases["rejected_a"].clone(),
            cases["ordinary_delivery"].clone(),
        ];
        for delivery in cases["deliveries_after_b"].as_array().unwrap() {
            frames.push(delivery["frame"].clone());
        }
        frames
    }

    #[test]
    fn publication_v1_round_trips_with_and_without_identity() {
        for mut wire in publication_frames() {
            let text = wire.to_string();
            let decoded = Message::from_frame(&text).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);

            // Older peers omit the field altogether, including on replies.
            wire.as_object_mut().unwrap().remove("publication_id");
            let decoded = Message::from_frame_bytes(wire.to_string().as_bytes()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn publication_v1_requires_a_canonical_uuid_when_present() {
        let canonical = "12345678-90ab-4cde-8fab-123456789abc";
        let invalid = [
            Value::Null,
            json!(42),
            json!({}),
            json!("not-a-uuid"),
            json!(canonical.to_uppercase()),
            json!(canonical.replace('-', "")),
            json!(format!("{{{canonical}}}")),
            json!(format!("urn:uuid:{canonical}")),
        ];
        for mut wire in publication_frames() {
            wire["publication_id"] = json!(canonical);
            let decoded: Message = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
            for bad in &invalid {
                wire["publication_id"] = bad.clone();
                let error = serde_json::from_value::<Message>(wire.clone()).unwrap_err();
                assert_eq!(error.to_string(), "invalid publication_id");
            }
        }
    }

    #[test]
    fn publication_v1_encoded_writer_matches_the_shared_frames() {
        use crate::invocation::encoded::EncodedJson;
        use std::sync::Arc;

        for wire in publication_frames() {
            let Message::InvokeFunction {
                invocation_id,
                function_id,
                data,
                fx_context,
                publication_id,
                ..
            } = serde_json::from_value(wire.clone()).unwrap()
            else {
                continue;
            };
            // Padding changes the encoding size, not the fixture's JSON value.
            for pad in [0, super::INVOKE_FRAME_WHOLE_UP_TO] {
                let raw: Arc<str> = format!("{data}{}", " ".repeat(pad)).into();
                let frame = super::invoke_frame_with_fx(
                    invocation_id,
                    &function_id,
                    EncodedJson::shared(raw.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    fx_context,
                    publication_id,
                )
                .unwrap();
                assert_eq!(Arc::strong_count(&raw), if pad == 0 { 1 } else { 2 });
                assert_eq!(
                    serde_json::from_str::<Value>(&frame.into_text()).unwrap(),
                    wire
                );
            }
        }
    }

    /// The exact text of an encoded `invokefunction` frame, the message a
    /// worker reassembles: the same whichever pieces the engine keeps it in.
    #[test]
    fn an_invoke_frame_is_this_exact_text() {
        use super::{Activation, Caller, invoke_frame};
        use crate::invocation::encoded::ObjectWriter;
        use serde_json::json;
        use std::sync::Arc;

        let payload: Arc<str> = Arc::from(json!({ "k": [1, "\u{e9}\"two\""] }).to_string());
        let mut writer = ObjectWriter::new();
        writer.field("observer_id", &"o-1");
        writer.shared_field("input", &payload);
        writer.field("duration_ms", &1.5);
        let data = writer.finish();
        let caller = Caller {
            worker_name: Some("iii-engine".to_string()),
            function_id: Some("orders::create".to_string()),
            ..Caller::default()
        };
        let activation = Activation {
            observer_id: "o-1".to_string(),
            activation_id: Some("a-1".to_string()),
        };
        let invocation_id: uuid::Uuid = "8d3c6f9e-0f4b-4e6a-9c1d-2b3a4c5d6e7f".parse().unwrap();
        let frame = invoke_frame(
            Some(invocation_id),
            "audit::record",
            data,
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
            Some("k=v"),
            Some(&json!({ "tenant": "t" })),
            Some(&caller),
            Some(2),
            Some(&activation),
        )
        .unwrap();
        // The text the engine wrote before it kept frames in pieces.
        let before = concat!(
            r#"{"type":"invokefunction","invocation_id":"8d3c6f9e-0f4b-4e6a-9c1d-2b3a4c5d6e7f","#,
            r#""function_id":"audit::record","#,
            r#""traceparent":"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01","#,
            r#""baggage":"k=v","metadata":{"tenant":"t"},"#,
            r#""caller":{"worker_name":"iii-engine","function_id":"orders::create"},"#,
            r#""observe_depth":2,"activation":{"observer_id":"o-1","activation_id":"a-1"},"#,
            "\"data\":{\"observer_id\":\"o-1\",\"input\":{\"k\":[1,\"\u{e9}\\\"two\\\"\"]},\"duration_ms\":1.5}}",
        );
        assert_eq!(frame.len(), before.len());
        // A frame this small is written whole: it holds no share of the
        // payload (see `a_large_invoke_frame_shares_the_payload`).
        assert_eq!(Arc::strong_count(&payload), 1);
        assert_eq!(frame.into_text(), before);
    }

    /// A frame above [`super::INVOKE_FRAME_WHOLE_UP_TO`] bytes shares the
    /// event's payload instead of copying it; one up to that size is
    /// written whole. Both are the same text.
    #[test]
    fn a_large_invoke_frame_shares_the_payload() {
        use super::{INVOKE_FRAME_WHOLE_UP_TO, invoke_frame};
        use crate::invocation::encoded::EncodedJson;
        use std::sync::Arc;

        let head = r#"{"type":"invokefunction","function_id":"f","data":"#;
        // The largest payload whose frame is written whole, and one byte more.
        let whole = INVOKE_FRAME_WHOLE_UP_TO - head.len() - 1;
        for (len, shares) in [(whole, false), (whole + 1, true)] {
            let payload: Arc<str> = Arc::from(format!("\"{}\"", "x".repeat(len - 2)));
            let frame = invoke_frame(
                None,
                "f",
                EncodedJson::shared(payload.clone()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            assert_eq!(frame.len(), head.len() + len + 1);
            assert_eq!(
                Arc::strong_count(&payload) == 2,
                shares,
                "payload of {len} bytes"
            );
            assert_eq!(frame.into_text(), format!("{head}{payload}}}"));
        }
    }
}
