// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::http::{HeaderMap, Uri};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::engine::{Engine, EngineTrait};
use crate::protocol::{CallAction, ErrorBody};
use crate::workers::stream::utils::{headers_to_map, query_to_multi_map};
use crate::workers::worker::WorkerManagerConfig;

use super::rbac_config::RbacConfig;

fn default_true() -> bool {
    true
}

fn default_context() -> Value {
    json!({})
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

pub struct Session {
    pub engine: Arc<Engine>,
    pub config: Arc<WorkerManagerConfig>,
    pub ip_address: String,
    pub session_id: Uuid,
    /// Grants scoped to one namespace each: `{ "orders": ["svc::*"] }`.
    ///
    /// The keys are also the namespaces this connection may declare on
    /// `engine::workers::register` and address on a call. An empty map means
    /// the auth function did not scope anything, and the connection keeps the
    /// pre-namespace behaviour: it may declare any namespace, and only
    /// `allowed_functions` applies.
    pub namespaces: HashMap<String, Vec<String>>,
    /// Grants that name no namespace. They apply in `default` only.
    pub allowed_functions: Vec<String>,
    /// Denials. Global on purpose: a denial that held in one namespace and not
    /// another would be a denial nobody can reason about, and deny-wins is the
    /// side to fail on.
    pub forbidden_functions: Vec<String>,
    pub allow_function_registration: bool,
    /// For the middleware and the registration hooks only.
    pub context: Value,
    /// For the functions this connection calls, as `caller.context`, and for
    /// the observers of those calls.
    pub caller_context: Option<Arc<Value>>,
    pub function_registration_prefix: Option<String>,
}

/// Whether two connections are the same principal: both on ports without
/// `rbac`, or both on RBAC ports with the same auth context, one that names
/// someone (an empty context names no one), and the same `caller_context`,
/// which tells two of its clients apart. A worker name is no proof: it is
/// whatever a connection declares.
pub(crate) fn same_principal(before: Option<&Session>, now: Option<&Session>) -> bool {
    let rbac = |session: Option<&Session>| session.is_some_and(|s| s.config.rbac.is_some());
    match (before, now) {
        (Some(before), Some(now)) if rbac(Some(before)) && rbac(Some(now)) => {
            let names_someone = match &before.context {
                Value::Null => false,
                Value::Object(fields) => !fields.is_empty(),
                _ => true,
            };
            names_someone
                && before.context == now.context
                && before.caller_context == now.caller_context
        }
        (Some(before), Some(now)) => !rbac(Some(before)) && !rbac(Some(now)),
        (None, None) => true,
        _ => false,
    }
}

impl Session {
    /// Whether this session's worker may declare `namespace` as its own.
    pub(crate) fn may_declare(&self, namespace: &str) -> bool {
        self.namespaces.is_empty() || self.namespaces.contains_key(namespace)
    }
}

#[derive(Deserialize, Debug)]
pub(crate) struct AuthResult {
    #[serde(default)]
    namespaces: HashMap<String, Vec<String>>,
    #[serde(default)]
    allowed_functions: Vec<String>,
    #[serde(default)]
    forbidden_functions: Vec<String>,
    #[serde(default = "default_true")]
    allow_function_registration: bool,
    #[serde(default = "default_context")]
    context: Value,
    /// An object once decoded (see [`Self::decode`]); any value until then, so
    /// that the refusal can name the field.
    #[serde(default)]
    caller_context: Option<Value>,
    #[serde(default)]
    function_registration_prefix: Option<String>,
}

/// The most `caller_context` may take as JSON text: every call of the session
/// carries it.
const MAX_CALLER_CONTEXT_BYTES: usize = 4096;

impl AuthResult {
    /// Decodes what the auth function returned. A `caller_context` that is not
    /// an object, or is too large, refuses the session: dropping it would let
    /// the connection in as one nobody vouched for.
    fn decode(value: Value) -> Result<Self, ErrorBody> {
        let auth: Self = serde_json::from_value(value)
            .map_err(|e| ErrorBody::new("AUTH_ERROR", e.to_string()))?;
        if let Some(context) = &auth.caller_context {
            if !context.is_object() {
                return Err(ErrorBody::new(
                    "AUTH_ERROR",
                    "caller_context must be a JSON object, or left out",
                ));
            }
            let bytes = serde_json::to_vec(context).map_or(usize::MAX, |text| text.len());
            if bytes > MAX_CALLER_CONTEXT_BYTES {
                return Err(ErrorBody::new(
                    "AUTH_ERROR",
                    format!(
                        "caller_context takes {bytes} bytes; at most {MAX_CALLER_CONTEXT_BYTES} \
                         are allowed"
                    ),
                ));
            }
        }
        Ok(auth)
    }
}

/// Auth result fields this engine ignores, with one warning per process.
const REMOVED_FIELDS: [&str; 2] = ["allowed_trigger_types", "allow_trigger_type_registration"];

/// Set once the removed auth result fields were warned about.
static REMOVED_FIELDS_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Logs one `warn` (per process: `warned` is [`REMOVED_FIELDS_WARNED`]) when
/// an auth function's result sets a removed field: registering an event
/// source is registering a function, gated by `allow_function_registration`
/// and the registration hook.
fn warn_removed_fields(result: &Value, warned: &std::sync::atomic::AtomicBool) {
    if REMOVED_FIELDS
        .iter()
        .any(|field| result.get(field).is_some())
        && !warned.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        tracing::warn!(
            fields = ?REMOVED_FIELDS,
            "the auth function's result sets fields this engine ignores; function registration \
             (allow_function_registration, on_function_registration_function_id) gates event \
             sources"
        );
    }
}

impl Session {
    /// What the listener's `middleware_function_id` is called with, for a
    /// call of `(namespace, function_id)` this session makes.
    pub(crate) fn middleware_input(
        &self,
        namespace: &str,
        function_id: &str,
        payload: Value,
        action: &Option<CallAction>,
    ) -> Value {
        let mut input = json!({
            "function_id": function_id,
            "payload": null,
            "action": action,
            "context": self.context,
            "namespace": namespace,
        });
        input["payload"] = payload; // moved: `json!` would copy it
        input
    }

    pub(crate) async fn authenticate(
        engine: &Engine,
        rbac_config: Option<RbacConfig>,
        uri: Uri,
        headers: HeaderMap,
        ip_address: String,
    ) -> Result<AuthResult, ErrorBody> {
        let query_params = query_to_multi_map(uri.query());
        let headers = headers_to_map(&headers);
        let Some(auth_fn_id) = rbac_config.and_then(|c| c.auth_function_id) else {
            return Ok(AuthResult {
                namespaces: HashMap::new(),
                allowed_functions: vec![],
                forbidden_functions: vec![],
                allow_function_registration: true,
                context: json!({}),
                caller_context: None,
                function_registration_prefix: None,
            });
        };

        let auth_input = json!({
            "headers": headers,
            "query_params": query_params,
            "ip_address": ip_address,
        });

        let result = engine
            .call(&auth_fn_id, auth_input)
            .await
            .map_err(|e| ErrorBody::new("AUTH_ERROR", e.message))?;

        let Some(value) = result else {
            return Err(ErrorBody::new(
                "AUTH_ERROR",
                "auth function returned no result",
            ));
        };

        warn_removed_fields(&value, &REMOVED_FIELDS_WARNED);
        AuthResult::decode(value)
    }
}

// ---------------------------------------------------------------------------
// Session lifecycle
// ---------------------------------------------------------------------------

pub async fn handle_session(
    addr: SocketAddr,
    engine: Arc<Engine>,
    config: Arc<WorkerManagerConfig>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Session, ErrorBody> {
    let ip_address = addr.ip().to_string();
    let auth = Session::authenticate(
        &engine,
        config.rbac.clone(),
        uri,
        headers,
        ip_address.clone(),
    )
    .await?;

    Ok(Session {
        engine,
        config,
        ip_address,
        session_id: Uuid::new_v4(),
        namespaces: auth.namespaces,
        allowed_functions: auth.allowed_functions,
        forbidden_functions: auth.forbidden_functions,
        allow_function_registration: auth.allow_function_registration,
        context: auth.context,
        caller_context: auth.caller_context.map(Arc::new),
        function_registration_prefix: auth.function_registration_prefix,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::engine::{Handler, RegisterFunctionRequest};
    use crate::function::FunctionResult;

    fn removed_fields() -> Value {
        json!({
            "allowed_functions": ["orders::create"],
            "allow_function_registration": false,
            "allowed_trigger_types": ["cron"],
            "allow_trigger_type_registration": true,
        })
    }

    /// An auth function written for an earlier engine still authenticates:
    /// the removed fields are ignored, and the others apply.
    #[tokio::test]
    async fn an_auth_result_with_removed_fields_still_authenticates() {
        crate::workers::observability::metrics::ensure_default_meter();
        let engine = Engine::new();
        engine.register_function_handler(
            RegisterFunctionRequest {
                function_id: "test::auth".to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
            Handler::new(|_: Value| async move { FunctionResult::Success(Some(removed_fields())) }),
        );
        let rbac = RbacConfig {
            auth_function_id: Some("test::auth".to_string()),
            expose_functions: vec![],
            on_function_registration_function_id: None,
            on_observer_registration_function_id: None,
        };
        let auth = Session::authenticate(
            &engine,
            Some(rbac),
            "/".parse().unwrap(),
            HeaderMap::new(),
            "127.0.0.1".to_string(),
        )
        .await
        .expect("authenticates");
        assert_eq!(auth.allowed_functions, vec!["orders::create".to_string()]);
        assert!(!auth.allow_function_registration);
    }

    #[test]
    fn a_caller_context_is_an_object_of_bounded_size() {
        let decode = |context: Value| AuthResult::decode(json!({ "caller_context": context }));

        let auth = decode(json!({ "session_id": "s-1" })).expect("an object");
        assert_eq!(auth.caller_context.unwrap()["session_id"], "s-1");
        // Left out or `null`: nothing is known about the caller.
        assert!(decode(Value::Null).unwrap().caller_context.is_none());
        assert!(
            AuthResult::decode(json!({}))
                .unwrap()
                .caller_context
                .is_none()
        );

        // `{"k":"..."}` is 8 bytes around the text.
        let sized = |bytes: usize| json!({ "k": "x".repeat(bytes - 8) });
        assert!(decode(sized(MAX_CALLER_CONTEXT_BYTES)).is_ok());
        let not_an_object = "caller_context must be a JSON object, or left out";
        let too_large = "caller_context takes 4097 bytes; at most 4096 are allowed";
        for (refused, message) in [
            (json!("s-1"), not_an_object),
            (json!(["s-1"]), not_an_object),
            (json!(1), not_an_object),
            (sized(MAX_CALLER_CONTEXT_BYTES + 1), too_large),
        ] {
            let error = decode(refused).expect_err("refused");
            assert_eq!(error.code, "AUTH_ERROR");
            assert_eq!(error.message, message);
        }
    }

    /// The removed fields log one warning, naming them and what gates event
    /// sources instead, however many results carry them; a result without
    /// them logs nothing.
    #[test]
    fn removed_auth_fields_log_one_warning() {
        let (_guard, logs) = crate::deprecation::test_support::capture();
        tracing::callsite::rebuild_interest_cache();
        let warned = AtomicBool::new(false);
        warn_removed_fields(&json!({ "allowed_functions": [] }), &warned);
        assert!(logs.contents().is_empty(), "{}", logs.contents());
        for _ in 0..3 {
            warn_removed_fields(&removed_fields(), &warned);
        }
        let logs = logs.contents();
        let lines: Vec<&str> = logs.lines().collect();
        assert_eq!(lines.len(), 1, "{logs}");
        for expected in [
            "WARN",
            "allowed_trigger_types",
            "allow_trigger_type_registration",
            "allow_function_registration",
            "on_function_registration_function_id",
        ] {
            assert!(lines[0].contains(expected), "{expected}: {}", lines[0]);
        }
    }
}
