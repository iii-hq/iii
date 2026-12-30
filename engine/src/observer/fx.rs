// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Observe is a read of the source worker and a prospective call of the target.
//! Normal event deliveries start a new tree under the current creator's limit;
//! a host explicitly calling through an observer cannot clear an inherited limit.

#[cfg(test)]
mod tests;

use std::sync::Arc;

use iii_fx_policy::{EarnedGrade, FunctionId, Name, ScopeLimit};
use serde_json::{Map, json};
use uuid::Uuid;

use super::{
    Deps, FnKey, Observer, ObserverRegistry,
    dispatch::{Middleware, ObserverCall},
    lifecycle::Observing,
};
use crate::{
    engine::{
        ENQUEUE_PROVIDER_FUNCTION_ID,
        fx_graph::{AckWait, EndpointEvidence, RouteEvidence, RouteInput},
        restricted_middleware_refusal,
    },
    function::HandlerFn,
    fx::{
        context::FxPath,
        function_policy::ReferencePlan,
        route::{RouteCheck, projected_job},
    },
    protocol::{CallAction, DEFAULT_NAMESPACE, ErrorBody},
    worker_connections::WorkerConnection,
    workers::worker::rbac_session::Session,
};

/// What a call through an observer runs, checked: the target, or the middleware of the observing
/// worker's listener in its place.
pub(super) struct CheckedObserverRoute {
    pub handler: Arc<HandlerFn>,
    pub path: Option<FxPath>,
    /// Who observed when the route was chosen.
    pub observing: Observing,
    /// The middleware, with its input.
    pub middleware: Option<(Middleware, serde_json::Value)>,
}

/// A function id that the args of an observer give at a marked place of the `args_format`.
pub(super) struct Named {
    pub function: FnKey,
    field: String,
}

impl Named {
    /// `error`, with where the id is: the caller of `observe` gave it, not a call.
    pub(super) fn explain(&self, source: &FnKey, mut error: ErrorBody) -> ErrorBody {
        error.message = format!(
            "{} The args for {} give {} in {}.",
            error.message, source.1, self.function.1, self.field
        );
        error
    }

    /// The host of the source makes the call, on its own connection.
    pub(super) fn check_host(&self, source: &FnKey, code: &str) -> Result<(), ErrorBody> {
        if !crate::fx::seal::uses_own_connection(&self.function.1) {
            return Ok(());
        }
        let text = format!(
            "{} acts on the connection that calls it, so the args of an observer cannot give it.",
            self.function.1
        );
        Err(self.explain(source, ErrorBody::new(code, text)))
    }
}

/// Evidence captured from the producing handler or authenticated reporting socket, not from
/// `Caller` or a lookup during evaluation/delivery. Keep only the facts the read check needs,
/// not the entire graph snapshot (which can outlive a registration in either queue).
#[derive(Default)]
pub(super) enum SourceProvenance {
    #[default]
    Unknown,
    Hosted,
    Worker(Box<WorkerSource>),
}

pub(super) struct WorkerSource {
    owner: Uuid,
    name: Name,
    grade: EarnedGrade,
    graph_version: Box<str>,
}

impl SourceProvenance {
    fn capture(deps: &Deps, source: &FnKey, handler: &Arc<HandlerFn>) -> Self {
        let evidence = deps.fx.route_evidence(&source.0, &source.1, handler);
        Self::from_evidence(deps, source, evidence)
    }

    fn from_evidence(deps: &Deps, source: &FnKey, evidence: Option<RouteEvidence>) -> Self {
        match evidence {
            Some(RouteEvidence::Hosted) => Self::Hosted,
            Some(RouteEvidence::Worker {
                owner, snapshot, ..
            }) => {
                let owner_id = owner.to_string();
                let Ok(source_id) = FunctionId::new(&source.1) else {
                    return Self::Unknown;
                };
                let Some(view) = snapshot
                    .function(&source_id)
                    .filter(|view| view.live && view.owner == owner_id)
                else {
                    return Self::Unknown;
                };
                let Ok(name) = deps
                    .workers
                    .get_worker_name(&owner)
                    .and_then(|label| Name::new(&label).ok())
                    .map_or_else(|| Name::new(&owner_id), Ok)
                else {
                    return Self::Unknown;
                };
                Self::Worker(Box::new(WorkerSource {
                    owner,
                    name,
                    grade: view.hop.effective_grade(),
                    graph_version: snapshot.version().into(),
                }))
            }
            Some(RouteEvidence::PolicyFree) | None => Self::Unknown,
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Worker(source) => {
                std::mem::size_of::<WorkerSource>()
                    + source.name.as_str().len()
                    + source.graph_version.len()
            }
            Self::Hosted | Self::Unknown => 0,
        }
    }

    pub(super) fn for_worker(self, producer: Uuid) -> Self {
        match &self {
            Self::Worker(source) if source.owner == producer => self,
            _ => Self::Unknown,
        }
    }

    fn check_read(&self, source: &FnKey, scope: &ScopeLimit) -> Result<(), ErrorBody> {
        let WorkerSource {
            name,
            grade,
            graph_version,
            ..
        } = match self {
            Self::Unknown => return Err(missing_evidence(source)),
            Self::Hosted => return Ok(()),
            Self::Worker(worker) => worker.as_ref(),
        };
        if scope
            .tiers()
            .iter()
            .any(|tier| tier.limit().covers_worker_read(name))
        {
            return Ok(());
        }
        let tier = scope
            .tiers()
            .first()
            .ok_or_else(|| missing_evidence(source))?;
        let message = format!(
            "Observing {} requires read access to worker {name}",
            source.1
        );
        let details = Map::from_iter([
            ("function_id".into(), json!(source.1)),
            ("tier".into(), json!(tier.name())),
            ("tier_from".into(), json!(scope.origin())),
            ("grade_required".into(), json!(tier.grade())),
            ("grade_found".into(), json!(grade)),
            ("missing_text".into(), json!(message)),
            ("path".into(), json!([source.1])),
            (
                "change".into(),
                json!(format!(
                    "Observe a source you can read, or grant read access to {name} if intended."
                )),
            ),
            ("graph_version".into(), json!(graph_version)),
        ]);
        Err(ErrorBody::new("FX_DENIED", message).with_details(details))
    }
}

impl ObserverRegistry {
    pub(super) fn resolved_source(
        &self,
        source: &FnKey,
        handler: &Arc<HandlerFn>,
    ) -> SourceProvenance {
        // An already observed call may finish or drain after the first tier
        // arrives. Capture the actual producer even when no tier exists yet.
        self.deps.get().map_or(SourceProvenance::Unknown, |deps| {
            SourceProvenance::capture(deps, source, handler)
        })
    }

    pub(super) fn current_source(&self, source: &FnKey) -> SourceProvenance {
        let Some(deps) = self.deps.get() else {
            return SourceProvenance::Unknown;
        };
        deps.functions
            .get_handler(&source.0, &source.1)
            .map_or(SourceProvenance::Unknown, |handler| {
                SourceProvenance::capture(deps, source, &handler)
            })
    }

    /// The source of a call that `producer` ran: the function's host, or the worker that it
    /// replaced, which still ends its calls. Both have the same worker name, and a tier opens a
    /// source by that name.
    pub(super) fn source_run_by(&self, source: &FnKey, producer: Uuid) -> SourceProvenance {
        let current = self.current_source(source);
        match &current {
            SourceProvenance::Worker(host)
                if self.calls_its_own(producer, host.owner, &source.0, &source.1) =>
            {
                current
            }
            _ => SourceProvenance::Unknown,
        }
    }

    pub(super) fn check_fx_creation(
        &self,
        worker: &WorkerConnection,
        source: &FnKey,
        target: &FnKey,
        args: &serde_json::Value,
    ) -> Result<(), ErrorBody> {
        // The Observe frame does not carry a continuation. Do not allow a
        // restricted delivery to install unrestricted work for later.
        if !worker.fx_bindings.unused() {
            worker.fx_bindings.resolve(None, "")?;
        }
        let scope = worker.fx_scope.current.load();
        let Some(deps) = self.deps.get() else {
            return if scope.is_some() {
                Err(missing_evidence(source))
            } else {
                Ok(())
            };
        };
        if scope.is_none() && !deps.fx.has_policy() {
            return Ok(());
        }
        let observing = (worker.id, worker.session.as_deref());
        Self::check_fx_endpoints(deps, source, target, observing, scope.as_deref())?;
        if let Some(scope) = scope.as_deref() {
            self.check_named_fx(deps, scope, source, args)?;
        }
        Ok(())
    }

    /// The functions that `args` give for `source`, in the namespace where its host calls them:
    /// its own, and `default` for the functions of the engine (the rule of the SDKs).
    pub(super) fn named_functions(&self, source: &FnKey, args: &serde_json::Value) -> Vec<Named> {
        let mut named = Vec::new();
        if let Some(plan) = self.args_plan(source) {
            plan.named(args, "", &mut |field, id| {
                let hosted = id.starts_with("engine::") || id.starts_with("configuration::");
                let namespace = if hosted { DEFAULT_NAMESPACE } else { &source.0 };
                named.push(Named {
                    function: (namespace.to_owned(), id.to_owned()),
                    field: field.to_owned(),
                });
            });
        }
        named
    }

    /// Checks the functions that `args` give, as the target is checked. `Ok(Some(reason))`: one
    /// of them is not there yet, or waits for its evidence.
    fn check_named_fx(
        &self,
        deps: &Deps,
        scope: &ScopeLimit,
        source: &FnKey,
        args: &serde_json::Value,
    ) -> Result<Option<ErrorBody>, ErrorBody> {
        let mut waiting = None;
        for named in self.named_functions(source, args) {
            named.check_host(source, "FX_DENIED")?;
            let reason = if deps
                .functions
                .get_handler(&named.function.0, &named.function.1)
                .is_none()
            {
                Some(target_not_found(&named.function))
            } else {
                Self::check_fx_endpoint(deps, &named.function, false, Some(scope))
                    .map_err(|denied| named.explain(source, denied))?
            };
            if let Some(reason) = reason {
                waiting.get_or_insert_with(|| named.explain(source, reason));
            }
        }
        Ok(waiting)
    }

    /// Why the host of the source must not have `observer`: its host calls the functions that the
    /// args give, with no limits, so each one must be there and allowed.
    pub(super) fn named_fx_reason(
        &self,
        observer: &Observer,
        connection: Uuid,
    ) -> Option<ErrorBody> {
        let deps = self.deps.get()?;
        if observer.is_engine_owned() || !deps.workers.has_fx_scope() {
            return None;
        }
        if self
            .named_functions(&observer.function, &observer.args)
            .is_empty()
        {
            return None;
        }
        let Some(scope) = deps.workers.fx_scope(&connection) else {
            return Some(creator_gone());
        };
        self.check_named_fx(deps, scope?.as_ref(), &observer.function, &observer.args)
            .unwrap_or_else(Some)
    }

    /// The seal of the creator, for the functions that the args give: the check of the target.
    pub(super) fn check_sealed_names(&self, observer: &Observer) -> Result<(), ErrorBody> {
        let session = observer.observing().session;
        if session.is_none_or(|session| session.fx_seal.is_none()) {
            return Ok(());
        }
        for named in self.named_functions(&observer.function, &observer.args) {
            named.check_host(&observer.function, crate::protocol::FORBIDDEN)?;
            self.check_session_allows(observer, &named.function)
                .map_err(|denied| named.explain(&observer.function, denied))?;
        }
        Ok(())
    }

    // Missing endpoints or an exact handler still awaiting FX publication
    // can settle later. A definitive denial at either endpoint still rejects
    // creation, even if the other endpoint is not ready.
    fn check_fx_endpoints(
        deps: &Deps,
        source: &FnKey,
        target: &FnKey,
        observing: (Uuid, Option<&Session>),
        scope: Option<&ScopeLimit>,
    ) -> Result<Option<ErrorBody>, ErrorBody> {
        // A target that is not there yet can still be a function of the observing worker.
        let through_middleware = deps
            .functions
            .get_handler(&target.0, &target.1)
            .is_some_and(|handler| Self::through_middleware(deps, target, &handler, observing));
        if through_middleware {
            Self::check_middleware_route(deps, target, scope.is_some())?;
        }
        let mut publishing = None;
        for (key, reading) in [(source, true), (target, false)] {
            if let Some(reason) = Self::check_fx_endpoint(deps, key, reading, scope)? {
                publishing.get_or_insert(reason);
            }
        }
        Ok(publishing)
    }

    /// Whether a call of `target` by the observing worker goes through the middleware of its
    /// listener: the rule of [`Self::middleware_key`], from the publication of `handler`. The
    /// callers can hold a lock with which `function_owners` is not waited for. `false` too while
    /// `handler` has no publication: the check of the target waits for it.
    pub(super) fn through_middleware(
        deps: &Deps,
        target: &FnKey,
        handler: &Arc<HandlerFn>,
        (observing, session): (Uuid, Option<&Session>),
    ) -> bool {
        session.is_some_and(|session| session.config.middleware_function_id.is_some())
            && match deps.fx.route_evidence(&target.0, &target.1, handler) {
                Some(RouteEvidence::Worker { owner, .. }) => owner != observing,
                Some(RouteEvidence::Hosted) => !target.1.starts_with("engine::"),
                Some(RouteEvidence::PolicyFree) | None => false,
            }
    }

    /// As for a direct call: no middleware carries limits on, neither those of the call
    /// (`limited`) nor the ones that start at the target.
    fn check_middleware_route(deps: &Deps, target: &FnKey, limited: bool) -> Result<(), ErrorBody> {
        if limited || deps.fx.may_start_restricted_route(&target.0, &target.1) {
            return Err(restricted_middleware_refusal());
        }
        Ok(())
    }

    /// The policy of the middleware itself, for the call with `input`: it runs as a call of the
    /// engine, with no limits of the observer.
    pub(super) fn check_fx_middleware(
        &self,
        deps: &Deps,
        middleware: &Middleware,
        input: &serde_json::Value,
    ) -> Result<Option<FxPath>, ErrorBody> {
        if !deps.fx.has_policy() {
            return Ok(None);
        }
        let (namespace, function_id) = &middleware.key;
        RouteCheck {
            functions: &deps.functions,
            graphs: &deps.fx,
            observers: self,
            caller: None,
            session: None,
        }
        .call(
            namespace,
            function_id,
            &middleware.handler,
            None,
            RouteInput::Payload(input),
        )
    }

    fn check_fx_endpoint(
        deps: &Deps,
        key: &FnKey,
        reading: bool,
        scope: Option<&ScopeLimit>,
    ) -> Result<Option<ErrorBody>, ErrorBody> {
        if reading && scope.is_none() {
            return Ok(None);
        }
        let Some(handler) = deps.functions.get_handler(&key.0, &key.1) else {
            return Ok(None);
        };
        // Capture the exact endpoint once. A replacement can settle later;
        // never reread a marker after a denial and turn it into Pending.
        let evidence = match deps.fx.endpoint_evidence(
            &deps.functions,
            &key.0,
            &key.1,
            &handler,
            scope.is_some(),
        ) {
            EndpointEvidence::Pending => return Ok(Some(missing_evidence(key))),
            EndpointEvidence::Settled(evidence) => evidence,
        };
        let result = if let (true, Some(scope)) = (reading, scope) {
            SourceProvenance::from_evidence(deps, key, evidence).check_read(key, scope)
        } else {
            deps.fx
                .check_evidence(
                    &key.0,
                    &key.1,
                    evidence,
                    scope.map(FxPath::root).as_ref(),
                    RouteInput::Static,
                )
                .map(|_| ())
        };
        let Err(denied) = result else {
            return Ok(None);
        };
        // Evaluation runs outside the registry guard. Only the exact
        // endpoint's denial is final; never retry by name here.
        if deps.functions.with_function(&key.0, &key.1, |current| {
            current.is_some_and(|f| Arc::ptr_eq(&f.handler, &handler))
        }) {
            return Err(denied);
        }
        Ok(Some(missing_evidence(key)))
    }

    pub(super) fn pending_fx_reason(
        &self,
        observer: &Observer,
        observing: &Observing,
    ) -> Option<ErrorBody> {
        let deps = self.deps.get()?;
        if observer.is_engine_owned() || (!deps.workers.has_fx_scope() && !deps.fx.has_policy()) {
            return None;
        }
        let scope = if deps.workers.has_fx_scope() {
            match deps.workers.fx_scope(&observing.connection) {
                Some(scope) => scope,
                None => return Some(creator_gone()),
            }
        } else {
            None
        };
        let (source, target) = (&observer.function, &observer.target);
        let observing = (observing.connection, observing.session.as_deref());
        match Self::check_fx_endpoints(deps, source, target, observing, scope.as_deref()) {
            Ok(reason) => reason,
            Err(denied) => Some(denied),
        }
    }

    fn fx_observer_scope(
        &self,
        deps: &Deps,
        observer: &Observer,
    ) -> Result<Option<Arc<ScopeLimit>>, ErrorBody> {
        if observer.is_engine_owned() || !deps.workers.has_fx_scope() {
            return Ok(None);
        }
        deps.workers
            .fx_scope(&observer.observing_connection())
            .ok_or_else(creator_gone)
    }

    /// Whether only an acknowledged registration may get the calls of `observer`.
    pub(super) fn limits_target(&self, deps: &Deps, observer: &Observer) -> bool {
        !matches!(self.fx_observer_scope(deps, observer), Ok(None))
    }

    /// [`FxGraphs::unacknowledged`] of the target of `observer`.
    ///
    /// [`FxGraphs::unacknowledged`]: crate::engine::fx_graph::FxGraphs::unacknowledged
    pub(super) fn unacknowledged_target(
        &self,
        deps: &Deps,
        observer: &Observer,
        limited: bool,
        wait: &mut AckWait,
    ) -> Option<futures::future::BoxFuture<'static, ()>> {
        let limited = limited || self.limits_target(deps, observer);
        let (namespace, function_id) = &*observer.target;
        deps.fx
            .unacknowledged(namespace, function_id, limited, wait)
    }

    /// [`FxGraphs::moved`] of the target of `observer`.
    ///
    /// [`FxGraphs::moved`]: crate::engine::fx_graph::FxGraphs::moved
    pub(super) fn target_moved(
        &self,
        deps: &Deps,
        observer: &Observer,
        limited: bool,
        handler: &Arc<HandlerFn>,
        wait: &mut AckWait,
    ) -> bool {
        let limited = limited || self.limits_target(deps, observer);
        let (namespace, function_id) = &*observer.target;
        deps.fx
            .moved(namespace, function_id, limited, handler, wait)
    }

    fn route_check<'a>(&'a self, deps: &'a Deps, observer: &Observer) -> RouteCheck<'a> {
        RouteCheck {
            functions: &deps.functions,
            graphs: &deps.fx,
            observers: self,
            caller: (!observer.is_engine_owned()).then(|| observer.observing_connection()),
            session: None,
        }
    }

    /// Whether each activation of `observer` is checked before it takes a fire.
    pub(super) fn checks_activations(deps: &Deps, observer: &Observer) -> bool {
        deps.workers.has_fx_scope()
            || deps.fx.has_policy()
            || queues(observer) && observer.observing().session.is_some()
    }

    /// The session of the creator, for an observer that calls the queue provider.
    fn check_queued_job(
        observer: &Observer,
        job: impl FnOnce() -> serde_json::Value,
    ) -> Result<(), ErrorBody> {
        if !queues(observer) {
            return Ok(());
        }
        let observing = observer.observing();
        let Some(session) = observing.session else {
            return Ok(());
        };
        session
            .engine
            .check_queued_job(&session, Some(&observer.target.0), &job())
            .map_err(|refused| {
                if let Some(bond) = &session.fx_seal {
                    session.engine.log_sealed_refusal(
                        bond,
                        observing.connection,
                        refused.namespace,
                        refused.function_id,
                        "observer",
                    );
                }
                refused.error
            })
    }

    /// Check an event before it can consume a fire or enter the activation queue,
    /// and again against the exact handler the activation will dispatch to.
    ///
    /// `through_middleware`: the activation goes to the middleware of the observing worker's
    /// listener.
    pub(super) fn check_fx_activation(
        &self,
        deps: &Deps,
        observer: &Observer,
        source: &SourceProvenance,
        handler: &Arc<HandlerFn>,
        through_middleware: bool,
        project: &mut dyn FnMut(&ReferencePlan) -> serde_json::Value,
    ) -> Result<Option<FxPath>, ErrorBody> {
        // With a seal, a read of its own configuration entry stays closed: the event gives the names
        // of the job and not its data. An event that the engine cannot read is `null`: no job.
        Self::check_queued_job(observer, || projected_job(project))?;
        let scope = self.fx_observer_scope(deps, observer)?;
        if let Some(scope) = &scope {
            source.check_read(&observer.function, scope)?;
        } else if !deps.fx.has_policy() {
            return Ok(None);
        }
        let target = &*observer.target;
        if through_middleware {
            // The call that the middleware makes has its own check.
            Self::check_middleware_route(deps, target, scope.is_some())?;
            return Ok(None);
        }
        self.route_check(deps, observer).call(
            &target.0,
            &target.1,
            handler,
            scope.as_deref().map(FxPath::root).as_ref(),
            RouteInput::Projected(project),
        )
    }

    /// Resolve and check before the explicit call consumes a fire or a slot.
    /// Keep the exact handler that was checked through dispatch. `middleware`: the one of
    /// `observing`'s listener, when the target is called through it.
    pub(super) fn prepare_fx_observer_call(
        &self,
        observer: &Observer,
        producer: Uuid,
        parent: Option<FxPath>,
        call: &mut ObserverCall,
        observing: Observing,
        middleware: Option<Middleware>,
    ) -> Result<CheckedObserverRoute, ErrorBody> {
        let target = &*observer.target;
        let deps = self.deps.get().ok_or_else(|| {
            if parent.is_some() {
                missing_evidence(target)
            } else {
                ErrorBody::new("invocation_error", "the engine is shutting down")
            }
        })?;
        // Pin the exact handler before reading the sticky policy bit. A new
        // policy registration must never be selected after an unchecked fast path.
        let mut handler = deps
            .functions
            .get_handler(&target.0, &target.1)
            .ok_or_else(|| target_not_found(target))?;
        Self::check_queued_job(observer, || call.data.clone())?;
        // The host chooses the data of this call: the limits of its own session hold too.
        if queues(observer)
            && let Some(host) = deps.workers.get_worker(&producer)
            && let Some(session) = &host.session
        {
            session
                .engine
                .check_queued_job(session, Some(&target.0), &call.data)
                .map_err(|refused| refused.error)?;
        }
        let scope = self.fx_observer_scope(deps, observer)?;
        if let Some(scope) = &scope {
            self.source_run_by(&observer.function, producer)
                .check_read(&observer.function, scope)?;
        }
        let path = FxPath::with_worker(parent, scope.as_deref());
        if let Some(middleware) = middleware {
            Self::check_middleware_route(deps, target, path.is_some())?;
            let action = call.fire_and_forget.then_some(CallAction::Void);
            // Moved: only the middleware gets it.
            let input = middleware.input(target, call.data.take(), &action);
            let path = self.check_fx_middleware(deps, &middleware, &input)?;
            return Ok(CheckedObserverRoute {
                handler: middleware.handler.clone(),
                path,
                observing,
                middleware: Some((middleware, input)),
            });
        }
        let check = self.route_check(deps, observer);
        check.enter(&target.0, &target.1, &mut handler)?;
        if path.is_none() && !deps.fx.has_policy() {
            return Ok(CheckedObserverRoute {
                handler,
                path: None,
                observing,
                middleware: None,
            });
        }
        let path = check.call_current(
            &target.0,
            &target.1,
            &mut handler,
            path.as_ref(),
            RouteInput::Payload(&call.data),
        )?;
        Ok(CheckedObserverRoute {
            handler,
            path,
            observing,
            middleware: None,
        })
    }
}

fn queues(observer: &Observer) -> bool {
    observer.target.1 == ENQUEUE_PROVIDER_FUNCTION_ID
}

pub(super) fn target_not_found((namespace, function): &FnKey) -> ErrorBody {
    ErrorBody::new(
        "function_not_found",
        format!("Function {function} not found in namespace {namespace}."),
    )
}

fn creator_gone() -> ErrorBody {
    ErrorBody::new(
        "FX_DENIED",
        "The observer's creating connection is no longer live",
    )
}

fn missing_evidence(key: &FnKey) -> ErrorBody {
    ErrorBody::new(
        "FX_DENIED",
        format!(
            "No current FX policy evidence for {} in namespace {}",
            key.1, key.0
        ),
    )
}
