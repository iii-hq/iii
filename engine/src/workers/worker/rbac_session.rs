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
use crate::protocol::{
    CallAction, DEFAULT_NAMESPACE, ErrorBody, NAMESPACE_FORBIDDEN, WORKER_NAME_FORBIDDEN,
};
use crate::workers::engine_fn::sanitize_worker_text;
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
    pub context: Value,
    pub function_registration_prefix: Option<String>,
    /// The worker names this connection may register under, matched exactly.
    /// An empty list allows no name.
    pub worker_names: Option<Vec<String>>,
    /// When present, the name must also start with a nonempty listed prefix.
    pub worker_name_prefixes: Option<Vec<String>>,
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
    #[serde(default)]
    function_registration_prefix: Option<String>,
    #[serde(default)]
    worker_names: Option<Vec<String>>,
    #[serde(default)]
    worker_name_prefixes: Option<Vec<String>>,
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

/// Worker names with this prefix need an explicit grant on every listener.
const PAGE_PREFIX: &str = "page:";

impl Session {
    /// The stored name must satisfy every list that is set. A page name also
    /// needs a grant: a listed prefix that starts with `page:` or, when no
    /// prefix list is set, the exact name.
    pub(crate) fn may_hold_worker_name(&self, name: &str) -> bool {
        if let Some(names) = &self.worker_names
            && !names.iter().any(|allowed| allowed == name)
        {
            return false;
        }
        let reserved = name.starts_with(PAGE_PREFIX);
        match &self.worker_name_prefixes {
            Some(prefixes) => prefixes.iter().any(|prefix| {
                !prefix.is_empty()
                    && name.starts_with(prefix)
                    && (!reserved || prefix.starts_with(PAGE_PREFIX))
            }),
            None => !reserved || self.worker_names.is_some(),
        }
    }

    /// Why this session may not make the `engine::workers::register` call
    /// whose input is `data`: the [`Message::RegistrationRejected`] code, and
    /// the message for a caller that awaits the call. `None` when it may.
    ///
    /// The declared namespace must be one the session is scoped to, then the
    /// declared worker name one it may hold. The name is the one the engine
    /// stores and leases (see `sanitize_worker_text`); a register that declares
    /// none claims no name and is not refused for it.
    ///
    /// [`Message::RegistrationRejected`]: crate::protocol::Message::RegistrationRejected
    pub(crate) fn register_refusal(&self, data: &Value) -> Option<(&'static str, String)> {
        let namespace = data
            .get("namespace")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_NAMESPACE);
        if !self.may_declare(namespace) {
            let mut permitted: Vec<&str> = self.namespaces.keys().map(String::as_str).collect();
            permitted.sort_unstable();
            return Some((
                NAMESPACE_FORBIDDEN,
                format!(
                    "namespace '{}' not allowed for this session (permitted: {})",
                    namespace,
                    permitted.join(", ")
                ),
            ));
        }
        let name = data
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .and_then(sanitize_worker_text)?;
        if self.may_hold_worker_name(&name) {
            return None;
        }
        let listed = |items: &[String]| {
            let mut items: Vec<&str> = items.iter().map(String::as_str).collect();
            items.retain(|item| !item.is_empty());
            items.sort_unstable();
            if items.is_empty() {
                "none".to_string()
            } else {
                items.join(", ")
            }
        };
        let mut message = format!("worker name '{name}' not allowed for this session");
        match (&self.worker_names, &self.worker_name_prefixes) {
            (Some(names), Some(prefixes)) => message.push_str(&format!(
                " (permitted: {}; it must also start with one of: {})",
                listed(names),
                listed(prefixes)
            )),
            (Some(names), None) => message.push_str(&format!(" (permitted: {})", listed(names))),
            (None, Some(prefixes)) => {
                message.push_str(&format!(" (permitted prefixes: {})", listed(prefixes)))
            }
            (None, None) => {}
        }
        if name.starts_with(PAGE_PREFIX) {
            if self.worker_name_prefixes.is_some() {
                message.push_str(
                    "; a name starting with 'page:' needs a prefix that also starts with 'page:'",
                );
            } else if self.worker_names.is_none() {
                message.push_str(
                    "; a name starting with 'page:' needs a grant from the auth function: the \
                     exact name in worker_names, or a prefix starting with 'page:' in \
                     worker_name_prefixes",
                );
            }
        }
        Some((WORKER_NAME_FORBIDDEN, message))
    }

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
                function_registration_prefix: None,
                worker_names: None,
                worker_name_prefixes: None,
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
        serde_json::from_value(value).map_err(|e| ErrorBody::new("AUTH_ERROR", e.to_string()))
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
        function_registration_prefix: auth.function_registration_prefix,
        worker_names: auth.worker_names,
        worker_name_prefixes: auth.worker_name_prefixes,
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

    fn session(namespaces: &[&str], worker_names: Option<&[&str]>) -> Session {
        crate::workers::observability::metrics::ensure_default_meter();
        Session {
            engine: Arc::new(Engine::new()),
            config: Arc::new(WorkerManagerConfig::default()),
            ip_address: "127.0.0.1".to_string(),
            session_id: Uuid::new_v4(),
            namespaces: namespaces
                .iter()
                .map(|namespace| (namespace.to_string(), vec!["*".to_string()]))
                .collect(),
            allowed_functions: vec![],
            forbidden_functions: vec![],
            allow_function_registration: true,
            context: json!({}),
            function_registration_prefix: None,
            worker_names: worker_names.map(|names| names.iter().map(|n| n.to_string()).collect()),
            worker_name_prefixes: None,
        }
    }

    #[test]
    fn page_names_need_an_explicit_grant_and_both_lists_apply() {
        let page = "page:todos:1";
        let mut s = session(&[], None);
        assert!(!s.may_hold_worker_name(page));
        assert!(s.may_hold_worker_name("browser:1"));
        for prefixes in [vec![], vec![""], vec!["p", "page"]] {
            s.worker_name_prefixes = Some(prefixes.into_iter().map(String::from).collect());
            assert!(!s.may_hold_worker_name(page));
            assert!(!s.may_hold_worker_name("billing"));
        }
        s.worker_name_prefixes = Some(vec!["page:todos:".into(), "job:".into()]);
        assert!(s.may_hold_worker_name(page));
        assert!(s.may_hold_worker_name("job:1"));
        assert!(!s.may_hold_worker_name("page:todos2:1"));
        assert!(!s.may_hold_worker_name("todos"));
        assert!(s.register_refusal(&json!({})).is_none());
        s.worker_names = Some(vec![]);
        assert!(!s.may_hold_worker_name(page));
        s.worker_names = Some(vec![page.into(), "billing".into()]);
        assert!(s.may_hold_worker_name(page));
        assert!(!s.may_hold_worker_name("page:todos:2"));
        assert!(!s.may_hold_worker_name("billing"));
        s.worker_name_prefixes = None;
        assert!(s.may_hold_worker_name(page));
    }

    #[test]
    fn a_name_refusal_says_what_the_session_may_hold() {
        let list = |items: &[&str]| -> Option<Vec<String>> {
            Some(items.iter().map(|i| i.to_string()).collect())
        };
        let grant = "; a name starting with 'page:' needs a grant from the auth function: the exact \
                     name in worker_names, or a prefix starting with 'page:' in worker_name_prefixes";
        let prefix = "; a name starting with 'page:' needs a prefix that also starts with 'page:'";
        for (names, prefixes, name, end) in [
            (None, None, "page:x", grant.to_string()),
            (list(&["b", "a"]), None, "c", " (permitted: a, b)".into()),
            (list(&[]), None, "page:x", " (permitted: none)".into()),
            (
                None,
                list(&["page:todos:", "job:"]),
                "c",
                " (permitted prefixes: job:, page:todos:)".into(),
            ),
            (
                None,
                list(&["p", ""]),
                "page:x",
                format!(" (permitted prefixes: p){prefix}"),
            ),
            (
                list(&["page:x"]),
                list(&["page"]),
                "page:x",
                format!(" (permitted: page:x; it must also start with one of: page){prefix}"),
            ),
            (
                list(&["billing"]),
                list(&["job:"]),
                "billing",
                " (permitted: billing; it must also start with one of: job:)".into(),
            ),
        ] {
            let mut s = session(&[], None);
            s.worker_names = names;
            s.worker_name_prefixes = prefixes;
            assert_eq!(
                s.register_refusal(&json!({ "name": name })),
                Some((
                    WORKER_NAME_FORBIDDEN,
                    format!("worker name '{name}' not allowed for this session{end}")
                ))
            );
        }
    }

    /// `worker_names` absent or `null` leaves the field unset. A list, an empty one
    /// included, is kept as given.
    #[test]
    fn an_auth_result_reads_worker_names() {
        let read = |value: Value| {
            serde_json::from_value::<AuthResult>(value)
                .expect("decodes")
                .worker_names
        };
        assert_eq!(read(json!({})), None);
        assert_eq!(read(json!({ "worker_names": null })), None);
        assert_eq!(read(json!({ "worker_names": [] })), Some(vec![]));
        assert_eq!(
            read(json!({ "worker_names": ["billing"] })),
            Some(vec!["billing".to_string()])
        );
    }

    #[test]
    fn an_auth_result_reads_worker_name_prefixes() {
        let read = |value: Value| {
            serde_json::from_value::<AuthResult>(value)
                .expect("decodes")
                .worker_name_prefixes
        };
        assert_eq!(read(json!({})), None);
        assert_eq!(read(json!({ "worker_name_prefixes": null })), None);
        assert_eq!(read(json!({ "worker_name_prefixes": [] })), Some(vec![]));
        assert_eq!(
            read(json!({ "worker_name_prefixes": ["page:todos:"] })),
            Some(vec!["page:todos:".to_string()])
        );
    }

    /// A register is refused for a namespace outside the session's scope
    /// first, then for a name outside its `worker_names`, matched exactly
    /// against the name the engine stores. A register without a name claims none.
    #[test]
    fn register_refusal_follows_the_namespace_and_worker_name_grants() {
        let code =
            |session: &Session, data: Value| session.register_refusal(&data).map(|(code, _)| code);

        let unscoped = session(&[], None);
        assert_eq!(
            code(&unscoped, json!({ "name": "anything", "namespace": "x" })),
            None
        );

        let listed = session(&[], Some(&["billing", "audit"]));
        assert_eq!(code(&listed, json!({ "name": "billing" })), None);
        assert_eq!(code(&listed, json!({ "name": " bill\u{7}ing " })), None);
        for name in ["Billing", "billing-2", "audit::billing"] {
            assert_eq!(
                code(&listed, json!({ "name": name })),
                Some(WORKER_NAME_FORBIDDEN),
                "{name}"
            );
        }
        assert_eq!(code(&listed, json!({})), None);
        assert_eq!(code(&listed, json!({ "name": " \u{1b} " })), None);
        assert_eq!(
            listed.register_refusal(&json!({ "name": "ops" })),
            Some((
                WORKER_NAME_FORBIDDEN,
                "worker name 'ops' not allowed for this session (permitted: audit, billing)"
                    .to_string()
            ))
        );

        let none = session(&[], Some(&[]));
        assert_eq!(
            none.register_refusal(&json!({ "name": "billing" })),
            Some((
                WORKER_NAME_FORBIDDEN,
                "worker name 'billing' not allowed for this session (permitted: none)".to_string()
            ))
        );
        assert_eq!(code(&none, json!({})), None);

        let scoped = session(&["orders"], Some(&["billing"]));
        assert_eq!(
            code(&scoped, json!({ "name": "billing", "namespace": "orders" })),
            None
        );
        assert_eq!(
            code(&scoped, json!({ "name": "ops", "namespace": "orders" })),
            Some(WORKER_NAME_FORBIDDEN)
        );
        assert_eq!(
            code(&scoped, json!({ "name": "billing" })),
            Some(NAMESPACE_FORBIDDEN)
        );
        assert_eq!(
            code(&scoped, json!({ "name": "ops", "namespace": "analytics" })),
            Some(NAMESPACE_FORBIDDEN)
        );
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
