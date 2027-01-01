// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::{
    borrow::Borrow,
    hash::{Hash, Hasher},
    pin::Pin,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use colored::Colorize;
use dashmap::DashMap;
use futures::Future;
use serde_json::Value;
use uuid::Uuid;

use crate::invocation::encoded::EncodedJson;
use crate::protocol::*;
use crate::worker_connections::WorkerConnection;
use crate::workers::worker::rbac_session::Session;

pub enum FunctionResult<T, E> {
    Success(T),
    Failure(E),
    Deferred,
    NoResult,
}
type HandlerFuture = Pin<Box<dyn Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send>>;
/// Handler arguments: `(invocation_id, data, session, metadata)`. `metadata` is
/// the per-invocation sidecar carried alongside the payload (set by the caller
/// or by the observer that activated the call) — it travels as a distinct
/// channel rather than being folded into `data`.
pub type HandlerFn = dyn Fn(Option<Uuid>, Value, Option<Arc<Session>>, Option<Arc<Value>>) -> HandlerFuture
    + Send
    + Sync;
/// [`HandlerFn`] for a handler that sends its input on as JSON text (a
/// worker connection): the input comes already encoded, and is sent as is.
pub type EncodedHandlerFn = dyn Fn(Option<Uuid>, EncodedJson, Option<Arc<Session>>, Option<Arc<Value>>) -> HandlerFuture
    + Send
    + Sync;

/// A function's handler that takes its input encoded.
pub struct EncodedHandler {
    pub(crate) run: Box<EncodedHandlerFn>,
    /// The connection the handler sends each call to, when it does nothing
    /// else with one that has no fx limits: such a call can skip the handler
    /// (see [`crate::invocation::InvocationHandler::forward`]).
    pub(crate) forward_to: Option<WorkerConnection>,
}

#[derive(Clone)]
pub struct Function {
    pub handler: Arc<HandlerFn>,
    /// The same handler, taking its input already encoded, when it sends the
    /// input on as JSON text (a worker connection): the activations of one
    /// observed event share its encoded payloads instead of each copying
    /// and encoding them.
    pub encoded_handler: Option<Arc<EncodedHandler>>,
    pub _function_id: String,
    pub _description: Option<String>,
    pub request_format: Option<Value>,
    pub response_format: Option<Value>,
    pub metadata: Option<Value>,
    /// What the function does outside its process, as its worker registered
    /// it (iii fx). `None`: the function registered no effects; it is
    /// `unknown`.
    pub effects: Option<Arc<crate::fx::FunctionEffects>>,
}

impl AsRef<HandlerFn> for Function {
    fn as_ref(&self) -> &HandlerFn {
        self.handler.as_ref()
    }
}

impl Function {
    pub async fn call_handler(
        self,
        invocation_id: Option<Uuid>,
        data: Value,
        session: Option<Arc<Session>>,
    ) -> FunctionResult<Option<Value>, ErrorBody> {
        self.call_handler_with_metadata(invocation_id, data, session, None)
            .await
    }

    pub async fn call_handler_with_metadata(
        self,
        invocation_id: Option<Uuid>,
        data: Value,
        session: Option<Arc<Session>>,
        metadata: Option<Arc<Value>>,
    ) -> FunctionResult<Option<Value>, ErrorBody> {
        (self.handler)(invocation_id, data, session, metadata).await
    }
}

pub trait FunctionHandler {
    fn handle_function<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: Value,
        metadata: Option<Arc<Value>>,
    ) -> Pin<Box<dyn Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send + 'a>>;

    /// Whether [`Self::handle_encoded`] sends the encoded input on as is,
    /// rather than decoding it.
    fn takes_encoded(&self) -> bool {
        false
    }

    /// See [`EncodedHandler::forward_to`].
    fn forward_to(&self) -> Option<WorkerConnection> {
        None
    }

    /// [`Self::handle_function`] with the input already encoded as JSON. By
    /// default it is decoded first.
    fn handle_encoded<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: EncodedJson,
        metadata: Option<Arc<Value>>,
    ) -> Pin<Box<dyn Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send + 'a>> {
        self.handle_function(invocation_id, function_id, input.to_value(), metadata)
    }
}

/// What happened to a function in the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionChange {
    Registered,
    Unregistered,
}

/// Called synchronously on every register/remove with
/// `(change, namespace, function_id)`. Must not block.
pub type FunctionChangeListener = dyn Fn(FunctionChange, &str, &str) + Send + Sync;
type PublicationListener = dyn Fn(FunctionChange, &str, &str, &Arc<HandlerFn>) + Send + Sync;

tokio::task_local! {
    static PUBLISHING_HANDLER: Arc<PublishingHandler>;
}

struct PublishingHandler {
    handler: Arc<HandlerFn>,
    requires_fx_publication: bool,
    in_progress: AtomicBool,
}

#[derive(Clone, Copy)]
pub(crate) struct FxMarker {
    pub requires_policy: bool,
    pub in_progress: bool,
}

struct PublicationGuard<'a> {
    registry: &'a FunctionsRegistry,
    key: (String, String),
    marker: Arc<PublishingHandler>,
}

impl Drop for PublicationGuard<'_> {
    fn drop(&mut self) {
        self.registry
            .publishing
            .remove_if(&self.key, |_, current| Arc::ptr_eq(current, &self.marker));
    }
}

// Borrow both key components without changing the registry's stored tuple keys.
// Also how the observer registry looks up `(namespace, id)` without allocating.
pub(crate) trait FunctionKey {
    fn parts(&self) -> (&str, &str);
}

impl FunctionKey for (String, String) {
    fn parts(&self) -> (&str, &str) {
        (&self.0, &self.1)
    }
}

impl FunctionKey for (&str, &str) {
    fn parts(&self) -> (&str, &str) {
        *self
    }
}

impl Hash for dyn FunctionKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.parts().hash(state);
    }
}

impl PartialEq for dyn FunctionKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

impl Eq for dyn FunctionKey + '_ {}

impl<'a> Borrow<dyn FunctionKey + 'a> for (String, String) {
    fn borrow(&self) -> &(dyn FunctionKey + 'a) {
        self
    }
}

#[derive(Default)]
pub struct FunctionsRegistry {
    /// Keyed by `(namespace, function_id)`. The same function id may be
    /// registered once per namespace; lookups must always supply the namespace
    /// the caller is scoped to (see [`DEFAULT_NAMESPACE`]).
    pub functions: Arc<DashMap<(String, String), Function>>,
    pub(crate) active_scope: Arc<std::sync::Mutex<Option<crate::workers::reload::ScopeBuilder>>>,
    change_listener: Arc<RwLock<Option<Arc<FunctionChangeListener>>>>,
    /// The engine's internal publication listener also sees the exact handler
    /// being installed or removed; it must not look the id up again.
    observer_listener: Arc<RwLock<Option<Arc<PublicationListener>>>>,
    // Only the currently exposed registration can be awaiting its listener.
    publishing: DashMap<(String, String), Arc<PublishingHandler>>,
    /// Told of each registration.
    pub(crate) registered: Arc<tokio::sync::Notify>,
}

impl FunctionsRegistry {
    /// Constructs a registry with a detached scope cell.
    ///
    /// The resulting registry's `active_scope` is a fresh `Arc<Mutex<None>>`
    /// that is NOT shared with any `Engine`, so `begin_worker_scope` calls on
    /// an Engine will NOT be observed by functions registered here. This is
    /// only appropriate for isolated unit tests that do not exercise the
    /// scope API. Production code must go through [`Engine::new`], which
    /// constructs the registry via [`FunctionsRegistry::with_scope`] so the
    /// scope cell is shared.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_scope(
        scope: Arc<std::sync::Mutex<Option<crate::workers::reload::ScopeBuilder>>>,
    ) -> Self {
        Self {
            functions: Arc::new(DashMap::new()),
            active_scope: scope,
            change_listener: Arc::new(RwLock::new(None)),
            observer_listener: Arc::new(RwLock::new(None)),
            publishing: DashMap::new(),
            registered: Arc::default(),
        }
    }

    /// Installs the listener told about every register/remove (replacing any
    /// previous one). The engine uses it to call `engine::on-functions-changed`.
    pub fn set_change_listener(&self, listener: Arc<FunctionChangeListener>) {
        if let Ok(mut slot) = self.change_listener.write() {
            *slot = Some(listener);
        }
    }

    /// Installs the observer registry's listener. Told about every change
    /// before `change_listener`, so observers settle first.
    pub(crate) fn set_observer_listener(&self, listener: Arc<PublicationListener>) {
        if let Ok(mut slot) = self.observer_listener.write() {
            *slot = Some(listener);
        }
    }

    #[cfg(test)]
    pub(crate) fn observer_listener_for_test(&self) -> Arc<PublicationListener> {
        self.observer_listener.read().unwrap().clone().unwrap()
    }

    fn notify_change(
        &self,
        change: FunctionChange,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
    ) {
        let observer = self
            .observer_listener
            .read()
            .ok()
            .and_then(|slot| slot.clone());
        if let Some(listener) = observer {
            listener(change, namespace, function_id, handler);
        }
        let change_listener = self
            .change_listener
            .read()
            .ok()
            .and_then(|slot| slot.clone());
        if let Some(listener) = change_listener {
            listener(change, namespace, function_id);
        }
        if matches!(change, FunctionChange::Registered) {
            self.registered.notify_waiters();
        }
    }

    /// Registers `function` under [`DEFAULT_NAMESPACE`].
    ///
    /// Convenience wrapper over [`Self::register_function_ns`] for the many
    /// builtin/engine-internal workers that are not namespace-aware.
    pub fn register_function(&self, function_id: String, function: Function) {
        self.register_function_ns(DEFAULT_NAMESPACE, function_id, function);
    }

    pub fn register_function_ns(&self, namespace: &str, function_id: String, function: Function) {
        self.register_function_with_fx_ns(namespace, function_id, function, false);
    }

    pub(crate) fn register_function_with_fx_ns(
        &self,
        namespace: &str,
        function_id: String,
        function: Function,
        requires_fx_publication: bool,
    ) {
        tracing::info!(
            "{} Function {} in namespace {}",
            "[REGISTERED]".green(),
            function_id.purple(),
            namespace.purple()
        );
        let key = (namespace.to_string(), function_id.clone());
        if self.functions.contains_key(&key) {
            tracing::warn!(
                "Function {} is already registered in namespace {}. Overwriting.",
                function_id.purple(),
                namespace.purple()
            );
        }
        let handler = function.handler.clone();
        let marker = Arc::new(PublishingHandler {
            handler: handler.clone(),
            requires_fx_publication,
            in_progress: AtomicBool::new(true),
        });
        {
            // Keep marker replacement and handler exposure in the same order.
            // No registry lock goes into a listener.
            let mut publishing = self
                .publishing
                .entry(key.clone())
                .or_insert_with(|| marker.clone());
            *publishing = marker.clone();
            self.functions.insert(key.clone(), function);
        }
        let guard = PublicationGuard {
            registry: self,
            key,
            marker,
        };
        PUBLISHING_HANDLER.sync_scope(guard.marker.clone(), || {
            self.notify_change(
                FunctionChange::Registered,
                namespace,
                &function_id,
                &handler,
            );
        });
        drop(guard);

        // `function_ids` holds bare ids, not `(ns, id)`. Scopes only ever
        // capture in-process/builtin workers, which register into
        // DEFAULT_NAMESPACE, so a bare id is unambiguous for the scope's own
        // consumers. A non-default id can only land here via the process-wide
        // `active_scope` race documented on `Engine::begin_worker_scope` (a WS
        // `RegisterFunction` landing inside a builtin's scope window). That is
        // pre-existing and guarded downstream: `remove_worker_registrations`
        // skips ids present in `function_owners`, which every WS registration
        // populates.
        if let Ok(mut scope) = self.active_scope.lock()
            && let Some(builder) = scope.as_mut()
        {
            builder.function_ids.push(function_id);
        }
    }

    /// The registry exposes this immutable flag with the exact handler, before
    /// the listener can supply graph evidence. An old marker cannot vouch for
    /// its replacement. The publishing guard pins the flag through the read.
    pub(crate) fn publishing_without_fx_policy(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
    ) -> bool {
        self.publishing
            .get(&(namespace, function_id) as &dyn FunctionKey)
            .is_some_and(|marker| {
                !marker.requires_fx_publication && Arc::ptr_eq(&marker.handler, handler)
            })
    }

    /// Pin the marker (including its absence), then the visible function, as in
    /// publication. The reader may inspect the graph, but not reenter the registry.
    pub(crate) fn with_fx_marker<T>(
        &self,
        namespace: &str,
        function_id: &str,
        read: impl FnOnce(Option<&Function>, Option<FxMarker>) -> T,
    ) -> T {
        let entry = self
            .publishing
            .entry((namespace.to_owned(), function_id.to_owned()));
        self.with_function(namespace, function_id, |function| {
            let marker = match &entry {
                dashmap::mapref::entry::Entry::Occupied(entry) => Some(entry.get()),
                dashmap::mapref::entry::Entry::Vacant(_) => None,
            };
            let exact = marker.zip(function).and_then(|(marker, function)| {
                Arc::ptr_eq(&marker.handler, &function.handler).then(|| FxMarker {
                    requires_policy: marker.requires_fx_publication,
                    in_progress: marker.in_progress.load(Ordering::Acquire),
                })
            });
            read(function, exact)
        })
    }

    /// Commits only the callback for the still-exposed registration. Pin both
    /// the marker (against replacement) and the function (against removal)
    /// through the commit. The closure may write the FX graph, but must not
    /// acquire an owner lease or invoke listeners.
    pub(crate) fn commit_fx_publication<T>(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
        commit: impl FnOnce() -> T,
    ) -> Option<T> {
        let key = &(namespace, function_id) as &dyn FunctionKey;
        let current = self.publishing.get(key)?;
        let exact_callback = PUBLISHING_HANDLER
            .try_with(|marker| {
                Arc::ptr_eq(&current, marker) && Arc::ptr_eq(&marker.handler, handler)
            })
            .unwrap_or(false);
        if !exact_callback {
            return None;
        }
        let function = self.functions.get(key)?;
        Arc::ptr_eq(&function.handler, handler).then(commit)
    }

    /// FX finished its part of the synchronous registration listener, even
    /// if it could not produce evidence. Observer callbacks run after this.
    pub(crate) fn finish_fx_publication(handler: &Arc<HandlerFn>) {
        let _ = PUBLISHING_HANDLER.try_with(|marker| {
            if Arc::ptr_eq(&marker.handler, handler) {
                marker.in_progress.store(false, Ordering::Release);
            }
        });
    }

    pub fn remove(&self, namespace: &str, function_id: &str) {
        let removed = self
            .functions
            .remove(&(namespace, function_id) as &dyn FunctionKey);
        if let Some((_, function)) = removed {
            self.notify_change(
                FunctionChange::Unregistered,
                namespace,
                function_id,
                &function.handler,
            );
        }
        // Prunes by bare id across namespaces — see the note in
        // `register_function_ns`; the scope only holds default-ns builtin ids
        // outside the documented race.
        if let Ok(mut scope) = self.active_scope.lock()
            && let Some(builder) = scope.as_mut()
        {
            builder.function_ids.retain(|id| id != function_id);
        }
        tracing::info!(
            "{} Function {} in namespace {}",
            "[UNREGISTERED]".red(),
            function_id.purple(),
            namespace.purple()
        );
    }

    pub fn get(&self, namespace: &str, function_id: &str) -> Option<Function> {
        self.with_function(namespace, function_id, |function| function.cloned())
    }

    pub(crate) fn get_handler(&self, namespace: &str, function_id: &str) -> Option<Arc<HandlerFn>> {
        self.with_function(namespace, function_id, |function| {
            function.map(|function| Arc::clone(&function.handler))
        })
    }

    /// Whether another handler than `handler`, or none, has the function now.
    pub(crate) fn moved_from(
        &self,
        namespace: &str,
        function_id: &str,
        handler: &Arc<HandlerFn>,
    ) -> bool {
        self.with_function(namespace, function_id, |function| {
            function.is_none_or(|function| !Arc::ptr_eq(&function.handler, handler))
        })
    }

    /// The handler of `(namespace, function_id)`, and the one taking its input
    /// already encoded when it has one (see [`Function::encoded_handler`]),
    /// read together.
    pub(crate) fn get_handlers(
        &self,
        namespace: &str,
        function_id: &str,
    ) -> Option<(Arc<HandlerFn>, Option<Arc<EncodedHandler>>)> {
        self.with_function(namespace, function_id, |function| {
            function.map(|function| {
                (
                    Arc::clone(&function.handler),
                    function.encoded_handler.clone(),
                )
            })
        })
    }

    /// Read a descriptor synchronously; the callback must not re-enter the registry.
    pub(crate) fn with_function<T>(
        &self,
        namespace: &str,
        function_id: &str,
        read: impl FnOnce(Option<&Function>) -> T,
    ) -> T {
        tracing::debug!(
            "Searching for function {} in namespace {}",
            function_id,
            namespace
        );
        let entry = self
            .functions
            .get(&(namespace, function_id) as &dyn FunctionKey);
        read(entry.as_deref())
    }

    /// The error of a call whose function `namespace` does not have.
    pub(crate) fn not_found(&self, namespace: &str, function_id: &str) -> ErrorBody {
        let known = self.namespaces_for(function_id);
        let message = if known.is_empty() {
            crate::missing_function_hints::migration_message(function_id).unwrap_or_else(|| {
                format!("Function {function_id} not found in namespace {namespace}.")
            })
        } else {
            format!(
                "Function {function_id} not found in namespace {namespace}. It is registered in \
                 namespace(s): {}.",
                known.join(", ")
            )
        };
        ErrorBody {
            code: "function_not_found".into(),
            message,
            stacktrace: None,
            details: None,
        }
    }

    /// Every namespace that has `function_id` registered, sorted. Used to build
    /// the "did you mean" hint when a lookup misses in the caller's namespace.
    pub fn namespaces_for(&self, function_id: &str) -> Vec<String> {
        let mut namespaces: Vec<String> = self
            .functions
            .iter()
            .filter(|entry| entry.key().1 == function_id)
            .map(|entry| entry.key().0.clone())
            .collect();
        namespaces.sort();
        namespaces
    }

    pub fn iter(&self) -> dashmap::iter::Iter<'_, (String, String), Function> {
        self.functions.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    /// Helper: create a dummy function with a simple handler
    fn make_function(id: &str) -> Function {
        Function {
            handler: Arc::new(|_invocation_id, _input, _session, _metadata| {
                Box::pin(async { FunctionResult::Success(Some(serde_json::json!({"ok": true}))) })
            }),
            encoded_handler: None,
            _function_id: id.to_string(),
            _description: Some("test function".to_string()),
            request_format: None,
            response_format: None,
            metadata: None,
            effects: None,
        }
    }

    #[test]
    fn publication_marker_names_only_the_current_unfinished_handler() {
        let registry = Arc::new(FunctionsRegistry::new());
        let old = make_function("test::route");
        let new = make_function("test::route");
        let old_handler = old.handler.clone();
        let new_handler = new.handler.clone();
        let registry_weak = Arc::downgrade(&registry);
        let publishing =
            |registry: &FunctionsRegistry, ns: &str, id: &str, handler: &Arc<HandlerFn>| {
                registry.with_fx_marker(ns, id, |current, marker| {
                    current.is_some_and(|f| Arc::ptr_eq(&f.handler, handler))
                        && marker.is_some_and(|m| m.in_progress)
                })
            };
        registry.set_observer_listener(Arc::new(move |_, ns, id, handler| {
            let registry = registry_weak.upgrade().unwrap();
            assert!(publishing(&registry, ns, id, handler));
            if Arc::ptr_eq(handler, &old_handler) {
                registry.register_function_ns(ns, id.to_owned(), new.clone());
                assert!(!publishing(&registry, ns, id, handler));
            } else {
                assert!(Arc::ptr_eq(handler, &new_handler));
                assert!(!publishing(&registry, ns, id, &old_handler));
                FunctionsRegistry::finish_fx_publication(handler);
                assert!(!publishing(&registry, ns, id, handler));
            }
        }));
        registry.register_function(old._function_id.clone(), old);
        assert!(registry.publishing.is_empty());
    }

    // =========================================================================
    // FunctionResult variants
    // =========================================================================

    #[test]
    fn function_result_success_variant() {
        let result: FunctionResult<i32, String> = FunctionResult::Success(42);
        match result {
            FunctionResult::Success(v) => assert_eq!(v, 42),
            _ => panic!("expected Success"),
        }
    }

    #[test]
    fn function_result_failure_variant() {
        let result: FunctionResult<i32, String> = FunctionResult::Failure("err".to_string());
        match result {
            FunctionResult::Failure(e) => assert_eq!(e, "err"),
            _ => panic!("expected Failure"),
        }
    }

    #[test]
    fn function_result_deferred_variant() {
        let result: FunctionResult<i32, String> = FunctionResult::Deferred;
        match result {
            FunctionResult::Deferred => {}
            _ => panic!("expected Deferred"),
        }
    }

    #[test]
    fn function_result_no_result_variant() {
        let result: FunctionResult<i32, String> = FunctionResult::NoResult;
        match result {
            FunctionResult::NoResult => {}
            _ => panic!("expected NoResult"),
        }
    }

    // =========================================================================
    // Namespaces
    // =========================================================================

    #[test]
    fn same_function_id_coexists_across_namespaces() {
        let reg = FunctionsRegistry::new();
        reg.register_function_ns(
            "orders",
            "state::get".to_string(),
            make_function("orders_get"),
        );
        reg.register_function_ns(
            "analytics",
            "state::get".to_string(),
            make_function("analytics_get"),
        );

        assert_eq!(
            reg.get("orders", "state::get").unwrap()._function_id,
            "orders_get"
        );
        assert_eq!(
            reg.get("analytics", "state::get").unwrap()._function_id,
            "analytics_get"
        );
        assert_eq!(
            reg.namespaces_for("state::get"),
            vec!["analytics".to_string(), "orders".to_string()]
        );
    }

    #[test]
    fn register_function_defaults_to_default_namespace() {
        let reg = FunctionsRegistry::new();
        reg.register_function("my_fn".to_string(), make_function("my_fn"));
        assert!(reg.get(DEFAULT_NAMESPACE, "my_fn").is_some());
    }

    // =========================================================================
    // FunctionsRegistry
    // =========================================================================

    #[test]
    fn registry_new_is_empty() {
        let reg = FunctionsRegistry::new();
        assert!(reg.get(DEFAULT_NAMESPACE, "anything").is_none());
    }

    #[test]
    fn registry_default_is_empty() {
        let reg = FunctionsRegistry::default();
        assert!(reg.get(DEFAULT_NAMESPACE, "anything").is_none());
    }

    #[test]
    fn registry_register_and_get() {
        let reg = FunctionsRegistry::new();
        let func = make_function("my_fn");
        reg.register_function("my_fn".to_string(), func);
        let retrieved = reg.get(DEFAULT_NAMESPACE, "my_fn");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap()._function_id, "my_fn");
    }

    #[test]
    fn registry_get_nonexistent_returns_none() {
        let reg = FunctionsRegistry::new();
        assert!(reg.get(DEFAULT_NAMESPACE, "does_not_exist").is_none());
    }

    #[test]
    fn registry_remove_function() {
        let reg = FunctionsRegistry::new();
        reg.register_function("fn_to_remove".to_string(), make_function("fn_to_remove"));
        assert!(reg.get(DEFAULT_NAMESPACE, "fn_to_remove").is_some());
        reg.remove(DEFAULT_NAMESPACE, "fn_to_remove");
        assert!(reg.get(DEFAULT_NAMESPACE, "fn_to_remove").is_none());
    }

    #[test]
    fn registry_remove_nonexistent_does_not_panic() {
        let reg = FunctionsRegistry::new();
        reg.remove(DEFAULT_NAMESPACE, "no_such_fn"); // should not panic
    }

    #[test]
    fn registry_notifies_listener_on_register_and_effective_remove() {
        let reg = FunctionsRegistry::new();
        let seen: Arc<std::sync::Mutex<Vec<(FunctionChange, String, String)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        reg.set_change_listener(Arc::new(move |change, ns: &str, id: &str| {
            sink.lock()
                .unwrap()
                .push((change, ns.to_string(), id.to_string()));
        }));

        reg.register_function("fn1".to_string(), make_function("fn1"));
        reg.remove(DEFAULT_NAMESPACE, "fn1");
        // Removing an id that is not registered is not a change.
        reg.remove(DEFAULT_NAMESPACE, "fn1");

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                (
                    FunctionChange::Registered,
                    DEFAULT_NAMESPACE.to_string(),
                    "fn1".to_string()
                ),
                (
                    FunctionChange::Unregistered,
                    DEFAULT_NAMESPACE.to_string(),
                    "fn1".to_string()
                ),
            ]
        );
    }

    #[test]
    fn registry_iter() {
        let reg = FunctionsRegistry::new();
        reg.register_function("fn1".to_string(), make_function("fn1"));
        reg.register_function("fn2".to_string(), make_function("fn2"));

        let mut keys: Vec<(String, String)> = reg.iter().map(|entry| entry.key().clone()).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                (DEFAULT_NAMESPACE.to_string(), "fn1".to_string()),
                (DEFAULT_NAMESPACE.to_string(), "fn2".to_string()),
            ]
        );
    }

    #[test]
    fn registry_overwrite_existing_function() {
        let reg = FunctionsRegistry::new();
        let func1 = Function {
            handler: Arc::new(|_, _, _, _| Box::pin(async { FunctionResult::Success(None) })),
            encoded_handler: None,
            _function_id: "fn".to_string(),
            _description: Some("version 1".to_string()),
            request_format: None,
            response_format: None,
            metadata: None,
            effects: None,
        };
        let func2 = Function {
            handler: Arc::new(|_, _, _, _| Box::pin(async { FunctionResult::Success(None) })),
            encoded_handler: None,
            _function_id: "fn".to_string(),
            _description: Some("version 2".to_string()),
            request_format: None,
            response_format: None,
            metadata: None,
            effects: None,
        };
        reg.register_function("fn".to_string(), func1);
        reg.register_function("fn".to_string(), func2);
        let retrieved = reg.get(DEFAULT_NAMESPACE, "fn").unwrap();
        assert_eq!(retrieved._description, Some("version 2".to_string()));
    }

    #[test]
    fn function_metadata_and_formats() {
        let func = Function {
            handler: Arc::new(|_, _, _, _| Box::pin(async { FunctionResult::Success(None) })),
            encoded_handler: None,
            _function_id: "fn".to_string(),
            _description: None,
            request_format: Some(json!({"type": "object"})),
            response_format: Some(json!({"type": "string"})),
            metadata: Some(json!({"version": 1})),
            effects: None,
        };
        assert!(func._description.is_none());
        assert_eq!(func.request_format, Some(json!({"type": "object"})));
        assert_eq!(func.response_format, Some(json!({"type": "string"})));
        assert_eq!(func.metadata, Some(json!({"version": 1})));
    }

    // =========================================================================
    // Function::call_handler
    // =========================================================================

    #[tokio::test]
    async fn call_handler_returns_success() {
        let func = make_function("test");
        let result = func.call_handler(None, json!({}), None).await;
        match result {
            FunctionResult::Success(Some(val)) => {
                assert_eq!(val, json!({"ok": true}));
            }
            _ => panic!("expected Success with value"),
        }
    }

    #[tokio::test]
    async fn call_handler_with_invocation_id() {
        let invocation_id = Uuid::new_v4();
        let func = Function {
            handler: Arc::new(move |inv_id, _input, _session, _metadata| {
                Box::pin(async move {
                    if inv_id.is_some() {
                        FunctionResult::Success(Some(json!({"has_id": true})))
                    } else {
                        FunctionResult::Success(Some(json!({"has_id": false})))
                    }
                })
            }),
            encoded_handler: None,
            _function_id: "test_with_id".to_string(),
            _description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            effects: None,
        };
        let result = func
            .call_handler(Some(invocation_id), json!({}), None)
            .await;
        match result {
            FunctionResult::Success(Some(val)) => {
                assert_eq!(val["has_id"], true);
            }
            _ => panic!("expected Success"),
        }
    }

    #[tokio::test]
    async fn call_handler_failure() {
        let func = Function {
            handler: Arc::new(|_, _, _, _| {
                Box::pin(async {
                    FunctionResult::Failure(ErrorBody {
                        code: "test_error".to_string(),
                        message: "something failed".to_string(),
                        stacktrace: None,
                        details: None,
                    })
                })
            }),
            encoded_handler: None,
            _function_id: "failing_fn".to_string(),
            _description: None,
            request_format: None,
            response_format: None,
            metadata: None,
            effects: None,
        };
        let result = func.call_handler(None, json!({}), None).await;
        match result {
            FunctionResult::Failure(e) => {
                assert_eq!(e.code, "test_error");
                assert_eq!(e.message, "something failed");
            }
            _ => panic!("expected Failure"),
        }
    }
}
