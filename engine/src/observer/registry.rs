// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `observe` / `unobserve`, and the observing connection's lifecycle
//! (disconnect, grace, `Reattach`).

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use iii_filter::Filter;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    ById, Departed, FnKey, Held, ObserverRegistry,
    lifecycle::{
        CaptureSet, Deliver, Flags, NewObserver, ObserveSpec, Observer, Observing, Policy,
        Tombstone, Transition, capture_replacing, translate_legacy,
    },
    owner::check_options,
};
use crate::{
    engine::Engine,
    protocol::{
        DEFAULT_NAMESPACE, ErrorBody, INVALID_NAMESPACE, Message, ObserveSource, ObserveTarget,
        ObserverState, is_blank_namespace, observe_codes,
    },
    worker_connections::WorkerConnection,
};

/// Longest observer id accepted. Ids are client-generated UUIDs; the
/// bound only keeps a misbehaving client from filling memory.
const MAX_OBSERVER_ID_LEN: usize = 128;

/// A decoded `observe` message.
#[derive(Debug, Clone)]
pub struct ObserveRequest {
    pub id: String,
    pub source: ObserveSource,
    pub target: ObserveTarget,
    pub metadata: Option<Value>,
    pub max_fires: Option<u64>,
    pub expires_in_ms: Option<u64>,
    pub max_in_flight: Option<u32>,
}

impl ObserveRequest {
    /// The spec a replay is compared on (see [`ObserveSpec`]).
    fn spec(&self, default_max_in_flight: u32, resolved: Resolved) -> ObserveSpec {
        let namespace =
            |ns: &Option<String>| ns.clone().unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());
        let filters = match &self.source.filters {
            None => Filter::match_all().to_normalized(),
            Some(src) => Filter::parse(src)
                .map(|filter| filter.to_normalized())
                .unwrap_or_else(|_| src.clone()),
        };
        ObserveSpec {
            function: (
                namespace(&self.source.namespace),
                self.source.function_id.clone(),
            ),
            target: (
                namespace(&self.target.namespace),
                self.target.function_id.clone(),
            ),
            args: match &self.source.args {
                None | Some(Value::Null) => Value::Object(Map::new()),
                Some(args) => args.clone(),
            },
            filters,
            capture: resolved.capture,
            deliver: resolved.deliver,
            metadata: self.metadata.clone(),
            max_fires: self.max_fires,
            expires_in_ms: self.expires_in_ms,
            max_in_flight: self.max_in_flight.unwrap_or(default_max_in_flight),
        }
    }
}

fn reject(code: &str, message: impl Into<String>) -> ErrorBody {
    ErrorBody::new(code, message)
}

/// What an `observe` source makes of its observer.
#[derive(Debug, Clone, Copy)]
struct Resolved {
    capture: CaptureSet,
    deliver: Deliver,
    /// Translated to the old semantics, and why.
    legacy: Option<Legacy>,
}

/// Why an observer keeps the v0.25 semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Legacy {
    /// Its source carries `on` / `deliver` (decision 60).
    Fields,
    /// Its worker did not declare `observe.capture`: an rc or 0.25 SDK
    /// (decision 60).
    Worker,
}

/// What an `observe` source may carry, and what it makes of the observer:
/// known capture values; an older SDK's `on` / `deliver`, translated
/// (decision 60); otherwise a capture that fires on something. A worker that
/// did not declare `observe.capture` (`observe_capture` unset: an rc or 0.25
/// SDK) keeps the old semantics for every source, through the same
/// translation (decision 60).
fn resolve_source(source: &ObserveSource, observe_capture: bool) -> Result<Resolved, ErrorBody> {
    // Values a newer peer may send and this engine cannot honour.
    // Never defaulted: the observer would silently do
    // something other than what was asked.
    if let Some(unknown) = source
        .capture
        .iter()
        .flatten()
        .find(|capture| !capture.is_known())
    {
        return Err(unsupported("source.capture", unknown.as_str()));
    }
    match translate_legacy(
        source.on.as_ref(),
        source.deliver.as_ref(),
        source.capture.as_deref(),
        !observe_capture,
    ) {
        Err(message) => return Err(reject(observe_codes::INVALID_ARGS, message)),
        Ok(Some((capture, deliver))) => {
            let legacy = if source.on.is_some() || source.deliver.is_some() {
                Legacy::Fields
            } else {
                Legacy::Worker
            };
            return Ok(Resolved {
                capture,
                deliver,
                legacy: Some(legacy),
            });
        }
        Ok(None) => {}
    }
    let capture = match &source.capture {
        Some(list) => CaptureSet::resolve(list)
            .map_err(|message| reject(observe_codes::INVALID_ARGS, message))?,
        None => CaptureSet::DEFAULT,
    };
    Ok(Resolved {
        capture,
        deliver: if source.raw_input {
            Deliver::Input
        } else {
            Deliver::Payload
        },
        legacy: None,
    })
}

/// The deprecation warning of a translated observer, once per registration.
fn warn_legacy(id: &str, source: &ObserveSource, resolved: Resolved, legacy: Legacy) {
    let fields = source.legacy_fields().join(", ");
    let capture = capture_replacing(resolved.capture, resolved.deliver)
        .iter()
        .map(|capture| format!("\"{capture}\""))
        .collect::<Vec<_>>()
        .join(", ");
    if legacy == Legacy::Worker {
        tracing::warn!(
            observer_id = %id,
            "observer `{id}` comes from a worker that does not declare `observe.capture` \
             (an older SDK): it keeps the deprecated v0.25 semantics (it fires on successes \
             only and its payload carries exactly `source.capture`); they will be removed. \
             Upgrade the SDK and use `source.capture: [{capture}]`"
        );
        return;
    }
    tracing::warn!(
        observer_id = %id,
        fields = %fields,
        "observer `{id}` uses the deprecated `source.on` / `source.deliver` ({fields}): \
         translated for now; they will be removed. Use `source.capture: [{capture}]` \
         instead (`capture` decides which outcomes fire and what the payload carries)"
    );
}

/// The input of `rbac.on_observer_registration_function_id`: the
/// registration as the observing worker asked for it, and its session's
/// context.
fn registration_hook_input(
    id: &str,
    function: (&str, &str),
    target: (&str, &str),
    args: &Value,
    filters: Option<&Value>,
    metadata: Option<&Value>,
    context: &Value,
) -> Value {
    serde_json::json!({
        "observer_id": id,
        "function_id": function.1,
        "namespace": function.0,
        "args": args,
        "filters": filters,
        "target_function_id": target.1,
        "target_namespace": target.0,
        "metadata": metadata,
        "context": context,
    })
}

/// [`registration_hook_input`] for an observer that exists: the
/// registration its observing worker asked for (before a hook or a function
/// prefix rewrote it), its filters in normal form, absent when they match
/// everything.
fn requested_registration_hook_input(observer: &Observer, context: &Value) -> Value {
    let normalized;
    let (function, target, args, filters, metadata) = match observer.requested_spec() {
        Some(spec) => (
            &spec.function,
            &spec.target,
            &spec.args,
            &spec.filters,
            spec.metadata.as_ref(),
        ),
        None => {
            normalized = observer.filter.to_normalized();
            (
                &*observer.function,
                &*observer.target,
                &observer.args,
                &normalized,
                observer.metadata.as_ref(),
            )
        }
    };
    let filters = (!filters.as_object().is_some_and(Map::is_empty)).then_some(filters);
    registration_hook_input(
        &observer.id,
        (&function.0, &function.1),
        (&target.0, &target.1),
        args,
        filters,
        metadata,
        context,
    )
}

/// Calls the registration hook `hook` for observer `id` of connection
/// `worker`: its object answer, which may rewrite the registration, or
/// `None` when it denies it (any other answer, or a failed call).
async fn registration_hook(
    engine: &Engine,
    hook: &str,
    worker: Uuid,
    id: &str,
    input: Value,
) -> Option<Map<String, Value>> {
    match engine
        .call_value_with_metadata_ns(DEFAULT_NAMESPACE, hook, input, None)
        .await
    {
        Ok(Some(Value::Object(answer))) => Some(answer),
        other => {
            tracing::warn!(
                worker_id = %worker,
                observer_id = %id,
                result = ?other,
                "observer registration denied by hook"
            );
            None
        }
    }
}

fn owned_by_another_connection(id: &str) -> ErrorBody {
    reject(
        observe_codes::OBSERVER_ID_CONFLICT,
        format!("observer `{id}` is owned by another connection"),
    )
}

/// `suspended` because its observing worker is away (decision 47): not
/// disposed, not in `error`, its connection closed within the grace period.
fn left_behind(flags: &Flags) -> bool {
    flags.disposed.is_none() && flags.failed.is_none() && !flags.observing_connected
}

/// Whether `reason` disposed an observer for one of its owners alone (its
/// connection did not come back, or may not observe): the replicas that
/// shared it may observe it again.
pub(super) fn ended_with_its_owner(reason: &ErrorBody) -> bool {
    [
        observe_codes::OBSERVER_DISCONNECTED,
        observe_codes::FORBIDDEN,
    ]
    .contains(&reason.code.as_str())
}

/// The observers of `shares` that were used up, each under the id its replica
/// knew it by, with why.
fn used_up(
    shares: &[(String, Arc<Observer>)],
) -> impl Iterator<Item = (Arc<str>, Arc<ErrorBody>)> + '_ {
    shares.iter().filter_map(|(alias, observer)| {
        let reason = observer
            .with_flags(|flags| flags.tombstone.then(|| flags.disposed.clone()).flatten())?;
        (!ended_with_its_owner(&reason)).then(|| (Arc::from(alias.as_str()), reason))
    })
}

impl ObserverRegistry {
    /// Handles `observe` from `worker`: creates the observer, or answers a
    /// replay, and replies with `observeresult`. Every reply and every later
    /// `observerstatechanged` reach the observing worker in order.
    pub async fn observe(
        self: &Arc<Self>,
        engine: &Engine,
        worker: &WorkerConnection,
        request: ObserveRequest,
    ) {
        self.remember_runtime();
        let id = request.id.clone();
        if let Err(error) = self.create(engine, worker, request).await {
            tracing::debug!(
                worker_id = %worker.id,
                observer_id = %id,
                code = %error.code,
                message = %error.message,
                "observe rejected"
            );
            self.notify(
                worker.id,
                Message::ObserveResult {
                    id,
                    state: ObserverState::Error,
                    error: Some(error),
                    warnings: Vec::new(),
                },
            );
        }
    }

    /// Validates and stores the observer. On success the `observeresult` has
    /// already been queued; an `Err` is a rejection the caller reports.
    async fn create(
        self: &Arc<Self>,
        engine: &Engine,
        worker: &WorkerConnection,
        request: ObserveRequest,
    ) -> Result<(), ErrorBody> {
        if request.id.trim().is_empty() || request.id.len() > MAX_OBSERVER_ID_LEN {
            return Err(reject(
                observe_codes::INVALID_ARGS,
                format!(
                    "an observer id is a non-empty string of at most {MAX_OBSERVER_ID_LEN} bytes"
                ),
            ));
        }

        // The source's capture, before the replay below: a replay that carries
        // an invalid `on` / `deliver` or a capture that fires on nothing is
        // refused too, rather than answered as the observer it claims to be.
        // A translated one warns on every registration, replays included.
        let resolved = resolve_source(&request.source, worker.features.observe_capture())?;
        if let Some(legacy) = resolved.legacy {
            warn_legacy(&request.id, &request.source, resolved, legacy);
        }

        // A replay: the same spec from the observing connection is a no-op
        // that answers with the current state.
        let spec = request.spec(self.config().default_max_in_flight, resolved);
        // A replay of an observer this connection shares with replicas.
        if let Some(shared) = self
            .aliases
            .get(&(worker.id, request.id.clone()))
            .map(|shared| shared.clone())
        {
            match self.get(&shared) {
                Some(observer) if observer.spec_matches(&spec) => {
                    self.notify(
                        worker.id,
                        Message::ObserveResult {
                            id: request.id,
                            state: observer.state(),
                            error: None,
                            warnings: Vec::new(),
                        },
                    );
                    return Ok(());
                }
                Some(_) => {
                    return Err(reject(
                        observe_codes::OBSERVER_ID_CONFLICT,
                        format!(
                            "observer `{}` already exists with a different spec",
                            request.id
                        ),
                    ));
                }
                None => {
                    self.aliases.remove(&(worker.id, request.id.clone()));
                }
            }
        }
        let existing = self.get(&request.id);
        if let Some(existing) = &existing
            && existing.observing_connection() == worker.id
        {
            if !existing.spec_matches(&spec) {
                return Err(reject(
                    observe_codes::OBSERVER_ID_CONFLICT,
                    format!(
                        "observer `{}` already exists with a different spec",
                        request.id
                    ),
                ));
            }
            #[cfg(test)]
            super::interleave::point();
            // An observer in `error` answers its replay with that error, a
            // refusal (decision 56): it is disposed as it answers, so the
            // engine holds nothing under the id either.
            return self.answer_replay(existing, worker.id);
        }
        // A replay of an observer disposed meanwhile (max_fires, expiry, an
        // admin's dispose, a new connection of its worker replacing it) stays
        // disposed, whichever observer holds the id. A connection that heard
        // the disposal replays nothing more of it: the id is free for it.
        if let Some(tombstone) = self.tombstones.get(request.id.as_str())
            && tombstone.answers(worker.id, Instant::now())
        {
            let reason = ErrorBody::clone(&tombstone.reason);
            drop(tombstone);
            // Its replay answered, the connection has heard the disposal.
            if let Some(mut tombstone) = self.tombstones.get_mut(request.id.as_str())
                && tombstone.connection == worker.id
            {
                tombstone.heard = true;
            }
            self.notify(
                worker.id,
                Message::ObserveResult {
                    id: request.id,
                    state: ObserverState::Disposed,
                    error: Some(reason),
                    warnings: Vec::new(),
                },
            );
            return Ok(());
        }
        // Another connection's observer holds the id. Its own worker, back
        // on a new connection while it is suspended, replaces it (decision
        // 51) when the new observer is created: every check below runs
        // first, and the suspended observer keeps the id meanwhile. Anyone
        // else waits for the grace period to end.
        let (mut replacing, mut join) = (None, None);
        match existing {
            Some(existing) if self.left_behind_by(&existing, worker) => replacing = Some(existing),
            // A replica observing under the same id (one its code fixed):
            // the observer is theirs to share, once the checks below pass.
            Some(existing) if self.shares_with(engine, &existing, worker, &spec) => {
                join = Some(existing);
            }
            Some(_) => return Err(owned_by_another_connection(&request.id)),
            None => {}
        }

        for (field, function_id) in [
            ("source.function_id", &request.source.function_id),
            ("target.function_id", &request.target.function_id),
        ] {
            if function_id.trim().is_empty() {
                return Err(reject(
                    observe_codes::INVALID_ARGS,
                    format!("`{field}` is empty"),
                ));
            }
        }

        let ObserveRequest {
            id,
            source,
            target,
            metadata,
            max_fires,
            expires_in_ms,
            max_in_flight,
        } = request;

        for (field, value) in [
            ("source.namespace", &source.namespace),
            ("target.namespace", &target.namespace),
        ] {
            if is_blank_namespace(value) {
                return Err(reject(
                    INVALID_NAMESPACE,
                    format!(
                        "`{field}` is empty: name a namespace, or omit it to use `{DEFAULT_NAMESPACE}`"
                    ),
                ));
            }
        }

        for (field, value) in [
            ("max_fires", max_fires),
            ("expires_in_ms", expires_in_ms),
            ("max_in_flight", max_in_flight.map(u64::from)),
        ] {
            if value == Some(0) {
                return Err(reject(
                    observe_codes::INVALID_ARGS,
                    format!("`{field}` must be at least 1, or omitted"),
                ));
            }
        }

        let mut function_id = source.function_id.clone();
        let function_namespace = source
            .namespace
            .clone()
            .unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());
        let mut target_id = target.function_id.clone();
        let target_namespace = target
            .namespace
            .clone()
            .unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());
        // `null` is no args, stored (and shown to the host) as `{}`.
        let mut args = match &source.args {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(args) => args.clone(),
        };
        let mut filters = source.filters.clone();
        let mut activation_metadata = metadata;

        if let Some(session) = &worker.session {
            // An object answer may rewrite the registration, anything else
            // denies.
            if let Some(hook) = session
                .config
                .rbac
                .as_ref()
                .and_then(|rbac| rbac.on_observer_registration_function_id.as_ref())
            {
                let hook_input = registration_hook_input(
                    &id,
                    (&function_namespace, &function_id),
                    (&target_namespace, &target_id),
                    &args,
                    filters.as_ref(),
                    activation_metadata.as_ref(),
                    &session.context,
                );
                match registration_hook(engine, hook, worker.id, &id, hook_input).await {
                    Some(answer) => {
                        if let Some(s) = answer.get("function_id").and_then(Value::as_str) {
                            function_id = s.to_string();
                        }
                        if let Some(s) = answer.get("target_function_id").and_then(Value::as_str) {
                            target_id = s.to_string();
                        }
                        if let Some(v) = answer.get("args") {
                            args = if v.is_null() {
                                Value::Object(Map::new())
                            } else {
                                v.clone()
                            };
                        }
                        if let Some(v) = answer.get("filters") {
                            filters = (!v.is_null()).then(|| v.clone());
                        }
                        if let Some(v) = answer.get("metadata") {
                            activation_metadata = (!v.is_null()).then(|| v.clone());
                        }
                    }
                    None => {
                        return Err(reject(
                            observe_codes::FORBIDDEN,
                            "observer registration denied by the registration hook",
                        ));
                    }
                }
            }
            // A prefixed session's own functions live under `prefix::id`.
            if let Some(prefix) = &session.function_registration_prefix {
                target_id = format!("{prefix}::{target_id}");
            }
            for (namespace, function) in [
                (&function_namespace, &function_id),
                (&target_namespace, &target_id),
            ] {
                if !engine.is_function_allowed(session, Some(namespace), function) {
                    return Err(reject(
                        observe_codes::FORBIDDEN,
                        format!("function '{function}' not allowed in namespace '{namespace}'"),
                    ));
                }
            }
        }

        let function: FnKey = (function_namespace, function_id);
        let target_key: FnKey = (target_namespace, target_id);
        if function == target_key {
            return Err(reject(
                observe_codes::SELF_TARGET,
                format!("`{}` cannot be the target of its own observer", function.1),
            ));
        }
        self.check_target_invocable(&target_key)?;

        // `null` is absent, and absent matches every event.
        let filter = match &filters {
            Some(src) => {
                Filter::parse(src).map_err(|err| reject(err.code.as_str(), err.message))?
            }
            None => Filter::match_all(),
        };

        // Replicas (`worker_name_conflict: share`): one observer for all of
        // them. Held until the observer is created, so replicas observing at
        // once make one, and a replica leaving (`connection_closed`) does not
        // suspend an observer another one joins.
        let share_gate = crate::engine::shares_its_name(worker)
            .then(|| self.share_gate.lock().unwrap_or_else(|e| e.into_inner()));
        // A connection whose teardown began owns nothing more: its
        // `connection_closed` may have run already, and nobody would take
        // the observer from it.
        if share_gate.is_some()
            && worker
                .cleanup_claimed
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(reject(
                observe_codes::OBSERVER_DISCONNECTED,
                "the observing connection is closing",
            ));
        }
        // What the hook and the prefix made of the request: replicas share an
        // observer only when theirs came out the same, whatever they asked.
        let effective = share_gate.is_some().then(|| ObserveSpec {
            function: function.clone(),
            target: target_key.clone(),
            args: args.clone(),
            filters: filter.to_normalized(),
            metadata: activation_metadata.clone(),
            ..spec.clone()
        });
        let same = |observer: &Observer| {
            effective
                .as_ref()
                .is_some_and(|effective| observer.has_spec(effective))
        };
        if let Some(existing) = join {
            if same(&existing) && self.shares_with(engine, &existing, worker, &spec) {
                self.check_connection_limit(worker)?;
                self.co_own(&existing, worker.id, id, true);
                return Ok(());
            }
            // Its owners left meanwhile.
            if !self.left_behind_by(&existing, worker) {
                return Err(owned_by_another_connection(&id));
            }
            replacing = Some(existing);
        }
        if share_gate.is_some() {
            if let Some(shared) = self.shared_twin(engine, worker, &function, &spec, same) {
                self.check_connection_limit(worker)?;
                self.co_own(&shared, worker.id, id, true);
                return Ok(());
            }
            if let Some(suspended) = self.suspended_twin(worker, &function, &spec, same) {
                self.check_connection_limit(worker)?;
                if self.take_left_behind(&suspended, worker.id, &id) {
                    drop(share_gate);
                    self.announce_returned(&[suspended]);
                    return Ok(());
                }
            }
            self.warn_near_twin(engine, worker, &function, &spec);
        }

        let formats = self.function_formats(&function);
        let warnings = if let Some((request_format, response_format)) = &formats {
            let options = self.function_entry(&function).and_then(|e| e.options());
            check_options(options.as_ref(), &function, &args)?;
            filter
                .check_schema_paths(request_format.as_ref(), response_format.as_ref())
                .map_err(|err| reject(err.code.as_str(), err.message))?
        } else {
            // A missing source is a pending state. Validation runs when it registers.
            Vec::new()
        };

        let config = self.config();
        self.check_connection_limit(worker)?;
        // The observer this one replaces leaves the function as it joins.
        let replaced_here = usize::from(replacing.as_ref().is_some_and(|replaced| {
            *replaced.function == function && replaced.with_flags(left_behind)
        }));
        let on_function = self
            .function_entry(&function)
            .map(|e| e.limited_observer_count())
            .unwrap_or(0)
            .saturating_sub(replaced_here);
        if on_function >= config.max_per_function {
            return Err(reject(
                observe_codes::LIMIT_EXCEEDED,
                format!(
                    "`{}` already has {on_function} observers (observers.max_per_function)",
                    function.1
                ),
            ));
        }

        let target_available = self.is_registered(&target_key);
        let observer = Arc::new(Observer::new(NewObserver {
            id,
            target: self.target_key(target_key),
            spec: Some(spec),
            args,
            filter,
            capture: resolved.capture,
            deliver: resolved.deliver,
            metadata: activation_metadata,
            policy: Policy {
                max_fires,
                expires_in_ms,
                expires_at: expires_in_ms.map(|ms| Instant::now() + Duration::from_millis(ms)),
                max_in_flight: max_in_flight.unwrap_or(config.default_max_in_flight).max(1),
                max_queue: config.max_queue_per_observer,
            },
            warnings: warnings.clone(),
            observing: {
                let (worker_name, namespace) = self.worker_identity(worker.id);
                Observing {
                    connection: worker.id,
                    worker_name,
                    namespace,
                    session: worker.session.clone(),
                    // Its creation's answer is queued under its status lock,
                    // before any transition is reported (see `publish`).
                    answered: true,
                }
            },
            flags: Flags {
                observing_connected: true,
                function_available: formats.is_some(),
                target_available,
                owner_acked: self.acked_by_default(&function),
                returning: false,
                announced: None,
                rejected_by_owner: false,
                activated_once: false,
                failed: None,
                disposed: None,
                tombstone: true,
            },
            function: self.function_key(function),
        }));

        let inserted = self.publish(&observer, worker.id, warnings, replacing.as_ref());
        if inserted && let Some((_, stale)) = self.owners.remove(&observer.id) {
            // The observer it replaced was shared: the new one is not, yet.
            for (owner, alias) in stale {
                self.aliases.remove(&(owner, alias));
            }
        }
        if !inserted {
            // The suspended observer's connection came back meanwhile, or
            // another `observe` created the id first.
            return Err(match replacing {
                Some(_) => owned_by_another_connection(&observer.id),
                None => reject(
                    observe_codes::OBSERVER_ID_CONFLICT,
                    format!("observer `{}` was created concurrently", observer.id),
                ),
            });
        }

        // The registry may have changed between the checks above and the
        // insert; the listener only sees observers it can find.
        let function_available = self.is_registered(&observer.function);
        let target_available = self.is_registered(&observer.target);
        self.update(&observer, |flags| {
            flags.function_available = function_available;
            flags.target_available = target_available;
        });
        self.arm_expiry(&observer);
        drop(share_gate);
        // The connection went away while this `observe` was being handled:
        // its teardown may already have suspended its other observers, so
        // this one joins them (suspended, grace timer) instead of staying
        // active with nobody to report to.
        if worker
            .cleanup_claimed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.connection_closed(worker.id, worker.reattach_token);
        }
        Ok(())
    }

    /// Makes `observer` visible to every index, queues its `observeresult`
    /// and calls `engine::on-observers-changed` with the state it was created
    /// in, before any transition can be reported.
    ///
    /// With `replacing`, a suspended observer of the same worker under the
    /// same id (decision 51), the id passes from that observer to this one
    /// in one step: it is disposed here, unless its connection came back or
    /// it went meanwhile, and keeps the id until this one takes it, so no
    /// other `observe` finds the id free in between. Returns whether
    /// `observer` holds the id.
    pub(super) fn publish(
        self: &Arc<Self>,
        observer: &Arc<Observer>,
        connection: Uuid,
        warnings: Vec<String>,
        replacing: Option<&Arc<Observer>>,
    ) -> bool {
        let replaced = replacing.and_then(|previous| {
            self.dispose_left_behind(previous, connection)
                .map(|transition| (previous, transition))
        });
        // Under the status lock, which a transition takes: it is reported
        // after these, and a disposal, which finds the observer by its id,
        // finds its index entries too.
        let published = observer.with_state(|state, reason| {
            let took_id = match self.by_id.entry(ById(observer.clone())) {
                dashmap::mapref::entry::Entry::Occupied(held) => {
                    // The observer just disposed stays in `by_id` until it
                    // is settled below.
                    let took = replaced
                        .as_ref()
                        .is_some_and(|(previous, _)| Arc::ptr_eq(&held.key().0, previous));
                    if took {
                        held.replace_entry(());
                    }
                    took
                }
                dashmap::mapref::entry::Entry::Vacant(vacant) => {
                    vacant.insert(());
                    true
                }
            };
            if !took_id {
                return None;
            }
            self.index(observer, connection);
            self.state_counts.enter(state);
            // The engine hears nothing about the observers it owns.
            if !observer.is_engine_owned() {
                self.notify(
                    connection,
                    Message::ObserveResult {
                        id: observer.id.clone(),
                        state: state.clone(),
                        error: None,
                        warnings,
                    },
                );
            }
            Some(self.observer_changed(observer, state, reason))
        });
        if let Some((previous, transition)) = replaced {
            self.settle(previous, transition);
        }
        let Some(unqueued) = published else {
            return false;
        };
        if let Some(event) = unqueued {
            event.evaluate();
        }
        #[cfg(test)]
        super::interleave::point();
        self.attach_to_function(observer);
        // Whatever state it reached since its creation: a transition made
        // before it joined its function found it in no active set.
        self.refresh_observer(observer);
        true
    }

    /// Disposes an observer `expires_in_ms` after its creation.
    pub(super) fn arm_expiry(self: &Arc<Self>, observer: &Arc<Observer>) {
        let (Some(ms), Some(runtime)) = (observer.policy.expires_in_ms, self.runtime()) else {
            return;
        };
        let registry = Arc::downgrade(self);
        let weak_observer = Arc::downgrade(observer);
        let handle = runtime.spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            if let (Some(registry), Some(observer)) = (registry.upgrade(), weak_observer.upgrade())
            {
                registry.dispose(
                    &observer,
                    observe_codes::EXPIRED,
                    "the observer's expires_in_ms elapsed",
                );
            }
        });
        observer.set_expiry_timer(handle.abort_handle());
    }

    /// The worker name and namespace `connection` registered with
    /// (`engine::workers::register`), which identify its worker across
    /// connections. No name until it registered one. Each is shared with
    /// the connection's other observers when they hold the same, and the
    /// namespace `default` with every observer's.
    fn worker_identity(&self, connection: Uuid) -> (Option<Arc<str>>, Arc<str>) {
        let (name, namespace) = match self.deps.get() {
            Some(deps) => (
                deps.workers.get_worker_name(&connection),
                deps.workers.get_namespace(&connection),
            ),
            None => (None, DEFAULT_NAMESPACE.to_string()),
        };
        // One of the connection's observers, taken out of the index before
        // its status is read: a transition indexes under the status lock.
        let sibling = self
            .by_connection
            .get(&connection)
            .and_then(|held| held.iter().next().map(|held| held.0.clone()));
        let (held_name, held_namespace) = match sibling {
            Some(sibling) => sibling.observing_names(),
            None => (None, super::engine_owned::default_namespace()),
        };
        let name = name.map(|name| match held_name {
            Some(held) if *held == *name => held,
            _ => Arc::from(name),
        });
        let namespace = if *held_namespace == *namespace {
            held_namespace
        } else {
            Arc::from(namespace)
        };
        (name, namespace)
    }

    /// Whether `worker` may share `existing`, which a replica of its worker
    /// owns (`worker_name_conflict: share`): the same spec, a source a
    /// worker hosts (each replica keeps its own observer of an
    /// engine-hosted source), and `existing` live, its owner connected.
    fn shares_with(
        &self,
        engine: &Engine,
        existing: &Arc<Observer>,
        worker: &WorkerConnection,
        spec: &ObserveSpec,
    ) -> bool {
        let Some(deps) = self.deps.get() else {
            return false;
        };
        !existing.is_engine_owned()
            && existing.observing_connection() != worker.id
            && !self
                .owners
                .get(&existing.id)
                .is_some_and(|owners| owners.iter().any(|(owner, _)| *owner == worker.id))
            && existing.spec_matches(spec)
            && !(self.is_registered(&existing.function)
                && self.owner_of(&existing.function).is_none())
            && existing.with_flags(|flags| {
                flags.disposed.is_none() && flags.failed.is_none() && flags.observing_connected
            })
            && deps
                .workers
                .get_worker(&existing.observing_connection())
                .is_some_and(|owner| engine.same_replicas(worker, &owner))
    }

    /// The observer of `function` with `spec` that a replica of `worker`
    /// owns and `worker` may share, if any.
    fn shared_twin(
        &self,
        engine: &Engine,
        worker: &WorkerConnection,
        function: &FnKey,
        spec: &ObserveSpec,
        same: impl Fn(&Observer) -> bool,
    ) -> Option<Arc<Observer>> {
        self.function_entry(function)?
            .observers()
            .into_iter()
            .find(|observer| same(observer) && self.shares_with(engine, observer, worker, spec))
    }

    /// The suspended observer of `function` with `spec` that a replica of
    /// `worker` left behind, if any. `worker` observes with it rather than
    /// with one of its own, which would run beside it once that replica came
    /// back.
    fn suspended_twin(
        &self,
        worker: &WorkerConnection,
        function: &FnKey,
        spec: &ObserveSpec,
        same: impl Fn(&Observer) -> bool,
    ) -> Option<Arc<Observer>> {
        if self.is_registered(function) && self.owner_of(function).is_none() {
            return None;
        }
        self.function_entry(function)?
            .observers()
            .into_iter()
            .find(|observer| {
                same(observer)
                    && observer.spec_matches(spec)
                    && observer.with_flags(left_behind)
                    && self.left_behind_by(observer, worker)
            })
    }

    /// `connection` observes with `observer`, which a replica left behind, as
    /// `id` and with the counters it has. That replica owns it again when it
    /// comes back (`departed`, or its replay when it is on its way). Returns
    /// `false` when its grace period ended meanwhile. The caller holds
    /// `share_gate`, and then announces the observer.
    fn take_left_behind(&self, observer: &Arc<Observer>, connection: Uuid, id: &str) -> bool {
        let previous = observer.observing_connection();
        let mut taken = false;
        self.update(observer, |flags| {
            if left_behind(flags) {
                flags.observing_connected = true;
                flags.returning = true;
                taken = true;
            }
        });
        if !taken {
            return false;
        }
        self.co_own(observer, connection, id.to_string(), false);
        if let Some(alias) = self.leave_shared(observer, previous)
            && let Some(mut departed) = self.departed.get_mut(&previous)
        {
            departed.shares.push((alias, observer.clone()));
        }
        self.notify(
            connection,
            Message::ObserveResult {
                id: id.to_string(),
                state: observer.state(),
                error: None,
                warnings: Vec::new(),
            },
        );
        true
    }

    /// `connection` owns `observer` too, which it observed as `id`: its
    /// host is told nothing, and `connection` gets the observer's state when
    /// `answer` (its `observe` waits for it). The caller holds `share_gate`.
    fn co_own(&self, observer: &Arc<Observer>, connection: Uuid, id: String, answer: bool) {
        // Read before the entry is taken: a transition holds the status lock
        // while it reads `owners`.
        let creator = observer.observing_connection();
        {
            let mut owners = self
                .owners
                .entry(observer.id.clone())
                .or_insert_with(|| vec![(creator, observer.id.clone())]);
            if !owners.iter().any(|(owner, _)| *owner == connection) {
                owners.push((connection, id.clone()));
            }
            observer.count_owners(owners.len());
        }
        self.aliases
            .insert((connection, id.clone()), observer.id.clone());
        // Disposed meanwhile: `forget` was done with both maps.
        let live = self
            .get(&observer.id)
            .is_some_and(|current| Arc::ptr_eq(&current, observer));
        if !live {
            self.aliases.remove(&(connection, id.clone()));
            self.owners.remove_if(&observer.id, |_, owners| {
                owners.iter().any(|(owner, _)| *owner == connection)
            });
        }
        tracing::debug!(
            observer_id = %observer.id,
            connection = %connection,
            alias = %id,
            "a replica shares the observer"
        );
        if !answer {
            return;
        }
        self.notify(
            connection,
            Message::ObserveResult {
                id,
                state: observer.state(),
                error: None,
                warnings: Vec::new(),
            },
        );
    }

    /// `connection` stops owning `observer`, which replicas shared. Returns
    /// the id `connection` knew it by when other owners keep it: when
    /// `connection` observed for it, the next one does from now on, a
    /// connected one first. `None` (nothing changed) for an observer nobody
    /// shares, `connection` does not own, or `connection` alone owns: the
    /// last owner keeps the id it knows it by, for a replay after a
    /// reattach. The caller holds `share_gate`, so the next owner, if it is
    /// closing too, leaves after this one.
    pub(super) fn leave_shared(
        &self,
        observer: &Arc<Observer>,
        connection: Uuid,
    ) -> Option<String> {
        let (id, rest) = {
            let mut owners = self.owners.get_mut(&observer.id)?;
            let at = owners.iter().position(|(owner, _)| *owner == connection)?;
            if owners.len() == 1 {
                return None;
            }
            let (_, id) = owners.remove(at);
            observer.count_owners(owners.len());
            self.aliases.remove(&(connection, id.clone()));
            (id, owners.clone())
        };
        // A connected owner first, one not drained before the others.
        let drained = |owner: &Uuid| {
            self.deps
                .get()
                .and_then(|deps| deps.workers.get_worker(owner))
                .is_some_and(|worker| worker.is_draining())
        };
        let (next, _) = rest
            .iter()
            .find(|(owner, _)| self.notifiers.contains_key(owner) && !drained(owner))
            .or_else(|| {
                rest.iter()
                    .find(|(owner, _)| self.notifiers.contains_key(owner))
            })
            .or(rest.first())?;
        if observer.observing_connection() == connection {
            self.hand_over(observer, connection, *next);
        }
        Some(id)
    }

    /// The observers `connection` owns, its shares included, against
    /// `observers.max_per_connection`.
    fn check_connection_limit(&self, worker: &WorkerConnection) -> Result<(), ErrorBody> {
        let connection = worker.id;
        let observing = self
            .by_connection
            .get(&connection)
            .map(|ids| ids.len())
            .unwrap_or(0);
        // Only replicas share. ponytail: scans every alias; an index by
        // connection if replicas share thousands of observers.
        let shares = if crate::engine::shares_its_name(worker) {
            self.aliases
                .iter()
                .filter(|alias| alias.key().0 == connection)
                .filter(|alias| {
                    self.get(alias.value())
                        .is_some_and(|observer| observer.observing_connection() != connection)
                })
                .count()
        } else {
            0
        };
        let owned = observing + shares;
        if owned >= self.config().max_per_connection {
            return Err(reject(
                observe_codes::LIMIT_EXCEEDED,
                format!(
                    "this connection already owns {owned} observers (observers.max_per_connection)"
                ),
            ));
        }
        Ok(())
    }

    /// Warns when a replica of `worker` observes `function` with an
    /// observer that differs from `spec` only in fields other than its
    /// function, target and args: the two do not merge, and each runs.
    fn warn_near_twin(
        &self,
        engine: &Engine,
        worker: &WorkerConnection,
        function: &FnKey,
        spec: &ObserveSpec,
    ) {
        let Some(deps) = self.deps.get() else {
            return;
        };
        let Some(entry) = self.function_entry(function) else {
            return;
        };
        for observer in entry.observers() {
            let differences = observer.spec_differences(spec);
            if differences.is_empty()
                || !deps
                    .workers
                    .get_worker(&observer.observing_connection())
                    .is_some_and(|owner| engine.same_replicas(worker, &owner))
            {
                continue;
            }
            tracing::warn!(
                observer_id = %observer.id,
                function_id = %function.1,
                differs_in = %differences.join(", "),
                "A replica of this worker observes this function with an observer that \
                 differs only in {}: replicas share an observer only when its spec is \
                 identical, so both run",
                differences.join(", ")
            );
            return;
        }
    }

    /// A reattached connection owns, under the same ids, the shared
    /// observers its previous connection owned.
    fn move_shares(&self, previous: Uuid, connection: Uuid) {
        let moved: Vec<(String, String)> = self
            .aliases
            .iter()
            .filter(|alias| alias.key().0 == previous)
            .map(|alias| (alias.key().1.clone(), alias.value().clone()))
            .collect();
        for (alias, shared) in moved {
            self.aliases.remove(&(previous, alias.clone()));
            self.aliases.insert((connection, alias), shared.clone());
            if let Some(mut owners) = self.owners.get_mut(&shared) {
                for owner in owners.iter_mut().filter(|(owner, _)| *owner == previous) {
                    owner.0 = connection;
                }
            }
        }
    }

    /// Takes `observer`, just filed under `connection`, out again when it was
    /// disposed meanwhile: its other index entries are gone, and this one
    /// would count against the connection's cap forever. Returns whether it
    /// did.
    fn unfile_if_gone(&self, observer: &Arc<Observer>, connection: Uuid) -> bool {
        let live = self
            .by_id
            .get(&observer.id)
            .is_some_and(|current| Arc::ptr_eq(&current.key().0, observer));
        if !live {
            let gone = Held(observer.clone());
            self.by_connection
                .remove_if_mut(&connection, |_, observing| {
                    observing.remove(&gone);
                    observing.is_empty()
                });
        }
        !live
    }

    /// `observer` observes for `to` from now on, in `from`'s place: the
    /// activations run with `to`'s session, and its state goes to `to`.
    fn hand_over(&self, observer: &Arc<Observer>, from: Uuid, to: Uuid) {
        let observing = observer.observing();
        let session = self
            .deps
            .get()
            .and_then(|deps| deps.workers.get_worker(&to))
            .and_then(|worker| worker.session)
            .or(observing.session);
        observer.set_observing(Observing {
            connection: to,
            worker_name: observing.worker_name,
            namespace: observing.namespace,
            session,
            answered: true,
        });
        let held = Held(observer.clone());
        // `Held` hashes the observer's address, not its mutable state.
        #[allow(clippy::mutable_key_type)]
        let _ = self.by_connection.remove_if_mut(&from, |_, observing| {
            observing.remove(&held);
            observing.is_empty()
        });
        self.by_connection.entry(to).or_default().insert(held);
        self.unfile_if_gone(observer, to);
        tracing::info!(
            observer_id = %observer.id,
            from = %from,
            to = %to,
            "a shared observer's owner left; a replica observes for it"
        );
    }

    /// Whether `worker`, observing under the id of `existing` (another
    /// connection's observer), is that observer's worker back on a new
    /// connection while the observer is suspended: the same worker name in
    /// the same namespace, and `existing`'s observing connection away within
    /// its grace period (decision 51). Such an `observe` replaces `existing`
    /// when its observer is created ([`Self::publish`]). An observer
    /// disposed meanwhile frees the id anyway.
    ///
    /// A worker name is whatever a connection declares, so the two
    /// connections must also be the same principal: both on ports without
    /// `rbac`, or both on RBAC ports with the same auth context, one that
    /// names someone (an empty context names no one).
    fn left_behind_by(&self, existing: &Arc<Observer>, worker: &WorkerConnection) -> bool {
        if existing.is_engine_owned() {
            return false;
        }
        let observing = existing.observing();
        let (worker_name, namespace) = self.worker_identity(worker.id);
        let same_principal = crate::workers::worker::rbac_session::same_principal(
            observing.session.as_deref(),
            worker.session.as_deref(),
        );
        if worker_name.is_none()
            || observing.worker_name != worker_name
            || observing.namespace != namespace
            || !same_principal
        {
            return false;
        }
        existing.with_flags(|flags| flags.disposed.is_some() || left_behind(flags))
    }

    /// Disposes `previous`, the suspended observer a new connection of its
    /// worker replaces, when it is still suspended: under its status lock,
    /// which a `Reattach` takes too, so an observer whose connection came
    /// back first stays. The host let it go when the worker left, so nothing
    /// more is sent to it; the disposal leaves a tombstone, so the earlier
    /// connection, reattaching later, finds the observer disposed. Returns
    /// the transition, which the caller settles after the new observer has
    /// taken the id, or `None` when `previous` was not suspended.
    fn dispose_left_behind(
        &self,
        previous: &Arc<Observer>,
        connection: Uuid,
    ) -> Option<Transition> {
        let mut disposed = false;
        let transition = self.transition(previous, |flags| {
            if left_behind(flags) {
                flags.disposed = Some(Arc::new(ErrorBody::new(
                    observe_codes::OBSERVER_DISCONNECTED,
                    "replaced by an observe under its id from a new connection of its worker",
                )));
                disposed = true;
            }
        });
        if disposed {
            tracing::info!(
                observer_id = %previous.id,
                previous = %previous.observing().connection,
                connection = %connection,
                "a new connection of the observing worker replaces its observer"
            );
        }
        transition
    }

    /// Handles `unobserve` from `connection`: only the observing connection may
    /// dispose its observer this way.
    pub fn unobserve(&self, connection: Uuid, id: &str) {
        // A replica leaves an observer it shares, or disposes one it owns
        // alone, under the gate a joining replica holds: none joins an
        // observer being disposed. Only replicas share.
        let _gate = self
            .shares(connection)
            .then(|| self.share_gate.lock().unwrap_or_else(|e| e.into_inner()));
        // An observer this connection shares with replicas under `id`: it
        // stops owning it, the others keep it.
        if let Some(shared) = self
            .aliases
            .get(&(connection, id.to_string()))
            .map(|shared| shared.clone())
        {
            match self.get(&shared) {
                Some(observer) => {
                    #[cfg(test)]
                    super::interleave::point();
                    if self.leave_shared(&observer, connection).is_none()
                        && observer.observing_connection() == connection
                    {
                        #[cfg(test)]
                        super::interleave::point();
                        self.dispose_unobserved(&observer);
                    }
                }
                None => {
                    self.aliases.remove(&(connection, id.to_string()));
                }
            }
            return;
        }
        let Some(observer) = self.get(id) else {
            tracing::debug!(observer_id = %id, "unobserve for an unknown observer; ignoring");
            // Its handle is disposed: a tombstone of this connection (an
            // observer the engine disposed while the worker was away)
            // answers no later `observe` of the id.
            self.tombstones
                .remove_if(id, |_, tombstone| tombstone.connection == connection);
            return;
        };
        if observer.observing_connection() != connection {
            tracing::debug!(
                observer_id = %id,
                connection = %connection,
                "unobserve from a connection that does not own the observer; ignoring"
            );
            self.tombstones
                .remove_if(id, |_, tombstone| tombstone.connection == connection);
            return;
        }
        // Shared with replicas: the next one observes for it.
        if self.leave_shared(&observer, connection).is_some() {
            return;
        }
        #[cfg(test)]
        super::interleave::point();
        // A tombstone answers a replay of an observer disposed while its worker
        // was not looking. This worker asked for the disposal and replays no
        // handle it disposed, so the id is free for a new observer of its own
        // at once: a queue subscriber observing again under its stable id
        // finds its backlog.
        self.dispose_unobserved(&observer);
        self.tombstones
            .remove_if(id, |_, tombstone| tombstone.connection == connection);
    }

    /// `connection` is drained (`engine::workers::drain`): each shared
    /// observer it observes for passes to a connected co-owner that is not
    /// drained, if one is. It stays a co-owner: once the drain expires, or
    /// if that replica leaves first, it may observe again.
    pub(crate) fn drain_shares(&self, connection: Uuid) {
        let _gate = self.share_gate.lock().unwrap_or_else(|e| e.into_inner());
        let owned: Vec<String> = self
            .owners
            .iter()
            .filter(|owners| owners.value().iter().any(|(owner, _)| *owner == connection))
            .map(|owners| owners.key().clone())
            .collect();
        for id in owned {
            let heir = self.owners.get(&id).and_then(|owners| {
                owners.iter().map(|(owner, _)| *owner).find(|owner| {
                    *owner != connection
                        && self.notifiers.contains_key(owner)
                        && !self
                            .deps
                            .get()
                            .and_then(|deps| deps.workers.get_worker(owner))
                            .is_some_and(|worker| worker.is_draining())
                })
            });
            if let Some(heir) = heir
                && let Some(observer) = self.get(&id)
                && observer.observing_connection() == connection
            {
                // Its creator, which observes for it no more, is found by its
                // alias from now on, as the others are.
                let known_as = self.owners.get(&id).and_then(|owners| {
                    owners
                        .iter()
                        .find(|(owner, _)| *owner == connection)
                        .map(|(_, alias)| alias.clone())
                });
                if let Some(alias) = known_as {
                    self.aliases.insert((connection, alias), id.clone());
                }
                self.hand_over(&observer, connection, heir);
            }
        }
    }

    /// Whether `connection` may share observers: a replica
    /// (`worker_name_conflict: share`), or one the engine no longer knows.
    fn shares(&self, connection: Uuid) -> bool {
        self.deps
            .get()
            .and_then(|deps| deps.workers.get_worker(&connection))
            .is_none_or(|worker| crate::engine::shares_its_name(&worker))
    }

    /// The observing connection is gone: its observers are `suspended` for
    /// `observers.observer_grace_ms`, waiting for a `Reattach` that presents
    /// `reattach_token`, and disposed after that. The observers the engine
    /// disposed within `observers.observer_grace_ms` before the close wait
    /// with them, even with no observer left: their `disposed` may have been
    /// lost with the connection, so the `Reattach` (or, after the grace
    /// period, the connection's expired record) answers their replays with
    /// the disposal.
    pub fn connection_closed(self: &Arc<Self>, connection: Uuid, reattach_token: Uuid) {
        // Nothing more is queued for this connection.
        self.notifiers.remove(&connection);
        // Replicas leave the observers they share one at a time, and none is
        // suspended while a replica joins it (`create` holds the gate then):
        // an observer stays with a live owner, or is suspended with the last.
        // Held to the end: a replica takes an observer left behind once its
        // host let it go, and finds the record of who left it.
        // Only replicas share: another connection takes no lock here.
        let share_gate = self
            .shares(connection)
            .then(|| self.share_gate.lock().unwrap_or_else(|e| e.into_inner()));
        // The observers it shares with replicas stay with them, and a
        // `Reattach` within the grace period takes its shares back.
        let aliased: Vec<String> = if share_gate.is_some() {
            self.aliases
                .iter()
                .filter(|alias| alias.key().0 == connection)
                .map(|alias| alias.value().clone())
                .collect()
        } else {
            Vec::new()
        };
        let mut shares = Vec::new();
        for id in aliased {
            if let Some(observer) = self.get(&id)
                && let Some(alias) = self.leave_shared(&observer, connection)
            {
                shares.push((alias, observer));
            }
        }
        let observers: Vec<Arc<Observer>> = self
            .observing_for(connection)
            .into_iter()
            .filter(|o| o.observing_connection() == connection)
            .filter(|o| match self.leave_shared(o, connection) {
                Some(alias) => {
                    shares.push((alias, o.clone()));
                    false
                }
                None => true,
            })
            .collect();
        // After the index read: an observer `forget` took out of it filed
        // its tombstone first.
        let disposed = self.tombstones_in_effect(connection);
        if observers.is_empty() && disposed.is_empty() && shares.is_empty() {
            return;
        }
        // Suspended one by one, and taken out of their functions' active
        // sets together: one change of each function's set. The connection
        // that would hear about it is gone.
        let mut left = Vec::with_capacity(observers.len());
        let mut gone = Vec::new();
        for observer in &observers {
            if let Some(transition) =
                self.transition_telling(observer, |flags| flags.observing_connected = false, false)
            {
                let settled = self.settle_deferring_refresh(observer, transition);
                if settled.refresh {
                    left.push(observer.clone());
                }
                if settled.disposed {
                    gone.push(observer);
                }
            }
        }
        self.refresh_observers(&left);
        for observer in gone {
            self.forget(observer);
        }
        // Their functions' owners let them go until the worker reattaches.
        self.withdraw_all_while_away(&observers);
        // A returning observer may have held later returning observers of
        // the same function behind it. Once it leaves again, they can proceed.
        self.announce_returned(&observers);
        let Some(runtime) = self.runtime() else {
            for observer in &observers {
                self.dispose(
                    observer,
                    observe_codes::OBSERVER_DISCONNECTED,
                    "the observing worker disconnected",
                );
            }
            return;
        };
        let now = tokio::time::Instant::now();
        // A grace period past what an `Instant` holds ends in 30 years, as
        // `tokio::time::sleep` takes it.
        let deadline = now
            .checked_add(Duration::from_millis(self.config().observer_grace_ms))
            .unwrap_or_else(|| now + Duration::from_secs(86_400 * 365 * 30));
        if let Some(previous) = self.departed.insert(
            connection,
            Departed {
                token: reattach_token,
                deadline,
                timer: None,
                disposed,
                shares,
            },
        ) {
            if let Some(timer) = previous.timer {
                timer.abort();
            }
            // A second close keeps what the first one kept.
            if (!previous.disposed.is_empty() || !previous.shares.is_empty())
                && let Some(mut current) = self.departed.get_mut(&connection)
            {
                current.disposed.extend(previous.disposed);
                current.shares.extend(previous.shares);
            }
        }
        if self.queue_grace(deadline, connection) {
            return;
        }
        let registry = Arc::downgrade(self);
        let timer = runtime.spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(registry) = registry.upgrade() {
                registry.grace_due(connection, deadline);
            }
        });
        // Unless a `Reattach` or another close came first.
        if let Some(mut departed) = self.departed.get_mut(&connection)
            && departed.deadline == deadline
        {
            departed.timer = Some(timer.abort_handle());
        }
    }

    /// Takes the tombstones that `connection` held while it was there (see
    /// `tombstoned`) and returns those still in effect, with why: each
    /// one's observer the engine disposed (or a `Reattach` gave it) within
    /// `observers.observer_grace_ms`, unless the connection observes its id
    /// again. Its work is in proportion to those tombstones.
    fn tombstones_in_effect(&self, connection: Uuid) -> Vec<(Arc<str>, Arc<ErrorBody>)> {
        let Some((_, held)) = self.tombstoned.remove(&connection) else {
            return Vec::new();
        };
        let now = Instant::now();
        held.into_iter()
            .filter(|(until, _)| *until > now)
            .filter_map(|(until, id)| {
                let reason = self
                    .tombstones
                    .get(&*id)
                    .filter(|tombstone| {
                        tombstone.connection == connection && tombstone.until == until
                    })?
                    .reason
                    .clone();
                let observed_again = self
                    .get(&id)
                    .is_some_and(|observer| observer.observing_connection() == connection);
                (!observed_again).then_some((id, reason))
            })
            .collect()
    }

    /// The grace period that `connection`'s close started, ending at
    /// `deadline`, ended: its observers are disposed, unless a `Reattach`
    /// came first or a later close started another grace period.
    pub(super) fn grace_due(&self, connection: Uuid, deadline: tokio::time::Instant) {
        // A `Reattach` that claimed the record first owns these observers now.
        let Some((_, departed)) = self
            .departed
            .remove_if(&connection, |_, departed| departed.deadline == deadline)
        else {
            return;
        };
        self.end_grace(connection, departed);
    }

    /// Ends `connection`'s grace period now, whatever its deadline.
    #[cfg(test)]
    fn grace_elapsed(&self, connection: Uuid) {
        let Some((_, departed)) = self.departed.remove(&connection) else {
            return;
        };
        self.end_grace(connection, departed);
    }

    fn end_grace(&self, connection: Uuid, departed: Departed) {
        // A disposal that raced the close may have filed a tombstone after
        // the close took them.
        self.tombstoned.remove(&connection);
        for observer in self.observing_for(connection) {
            if observer.observing_connection() == connection {
                // Read as it is disposed: a replica may take it meanwhile.
                self.update(&observer, |flags| {
                    if !flags.observing_connected && flags.disposed.is_none() {
                        flags.disposed = Some(Arc::new(ErrorBody::new(
                            observe_codes::OBSERVER_DISCONNECTED,
                            "the observing worker did not reattach within \
                             observers.observer_grace_ms",
                        )));
                    }
                });
            }
        }
        // Every observer the connection owned is disposed now, each with a
        // tombstone: the ones just disposed and any disposed while it was
        // away. With the ones disposed shortly before it closed, they make
        // the record, which outlives a tombstone for a worker that comes
        // back late.
        let now = Instant::now();
        let mut disposed = departed.disposed;
        disposed.extend(used_up(&departed.shares));
        disposed.extend(
            self.tombstones
                .iter()
                .filter(|tombstone| tombstone.connection == connection && tombstone.until > now)
                .map(|tombstone| (tombstone.key().clone(), tombstone.reason.clone())),
        );
        self.remember_expired(connection, departed.token, disposed);
    }

    /// `Reattach` from `connection`, presenting `token` for `previous`:
    /// re-parents `previous`'s suspended observers, counters intact. Returns
    /// whether it did. Works whether `previous` is still being torn down or
    /// is long gone, as long as its grace period has not ended. After that,
    /// see [`Self::reattach_late`].
    ///
    /// `max_per_connection` is not applied again: these were created already.
    /// RBAC is: the new connection's session may be narrower, so an observer
    /// whose function or target it may not invoke is disposed `FORBIDDEN`,
    /// and so is one its `rbac.on_observer_registration_function_id` denies,
    /// called as at creation with the new session's context. An object
    /// answer keeps the observer as it is: a rewrite applies to a new
    /// registration.
    pub async fn reattach(
        self: &Arc<Self>,
        engine: &Engine,
        previous: Uuid,
        token: Option<&str>,
        connection: &WorkerConnection,
    ) -> bool {
        let new_connection = connection;
        let connection = new_connection.id;
        let Some(token) = token else {
            return false;
        };
        let Some((_, departed)) = self
            .departed
            .remove_if(&previous, |_, d| d.token.to_string() == token)
        else {
            self.reattach_late(previous, token, connection);
            return false;
        };
        if let Some(timer) = &departed.timer {
            timer.abort();
        }
        // `Held` hashes and compares the observer's address, which never
        // changes while the entry holds it: its interior mutability is not
        // part of the key.
        #[allow(clippy::mutable_key_type)]
        let held = self
            .by_connection
            .remove(&previous)
            .map(|(_, held)| held)
            .unwrap_or_default();
        let mut admitted = Vec::new();
        // A replica that takes one of them does it before or after all this.
        let share_gate = crate::engine::shares_its_name(new_connection)
            .then(|| self.share_gate.lock().unwrap_or_else(|e| e.into_inner()));
        for Held(observer) in held {
            let observing = observer.observing();
            if observing.connection != previous {
                continue;
            }
            observer.set_observing(Observing {
                connection,
                worker_name: observing.worker_name,
                namespace: observing.namespace,
                session: new_connection.session.clone(),
                answered: false,
            });
            self.by_connection
                .entry(connection)
                .or_default()
                .insert(Held(observer.clone()));
            if self.unfile_if_gone(&observer, connection) {
                continue;
            }
            // Its creator has no alias for `move_shares` to find it by.
            if let Some(mut owners) = self.owners.get_mut(&observer.id) {
                for owner in owners.iter_mut().filter(|(owner, _)| *owner == previous) {
                    owner.0 = connection;
                }
            }
            if let Some(session) = &observer.observing().session {
                let denied = [&*observer.function, &*observer.target].into_iter().find(
                    |(namespace, function)| {
                        !engine.is_function_allowed(session, Some(namespace), function)
                    },
                );
                if let Some((namespace, function)) = denied {
                    self.dispose(
                        &observer,
                        observe_codes::FORBIDDEN,
                        format!(
                            "function '{function}' not allowed in namespace '{namespace}' \
                             for the reconnected worker"
                        ),
                    );
                    self.note_tombstone_of(connection, &observer.id);
                    continue;
                }
            }
            admitted.push(observer);
        }
        self.move_shares(previous, connection);
        drop(share_gate);
        let hook = new_connection.session.as_ref().and_then(|session| {
            let hook = session
                .config
                .rbac
                .as_ref()?
                .on_observer_registration_function_id
                .as_ref()?;
            Some((hook, &session.context))
        });
        // The observers it shared with replicas when it closed, those still
        // observed: it owns them again under the ids it knew them by, when
        // the registration hook lets it, as it does its own observers.
        if !departed.shares.is_empty() {
            let mut granted = Vec::with_capacity(departed.shares.len());
            for (alias, observer) in &departed.shares {
                if observer.with_flags(|flags| flags.disposed.is_some()) {
                    continue;
                }
                if let Some((hook, context)) = hook {
                    let input = requested_registration_hook_input(observer, context);
                    if registration_hook(engine, hook, connection, alias, input)
                        .await
                        .is_none()
                    {
                        continue;
                    }
                }
                granted.push((alias, observer));
            }
            let _gate = self.share_gate.lock().unwrap_or_else(|e| e.into_inner());
            // A connection whose teardown began owns nothing more (as in
            // `create`): its `connection_closed` may have run already. Nor
            // does one on a listener whose workers do not share.
            let closing = !crate::engine::shares_its_name(new_connection)
                || new_connection
                    .cleanup_claimed
                    .load(std::sync::atomic::Ordering::SeqCst);
            for (alias, observer) in granted {
                // The observer it shared, still under its id: not another
                // one created under the id since.
                if closing
                    || !self
                        .get(&observer.id)
                        .is_some_and(|current| Arc::ptr_eq(&current, observer))
                {
                    continue;
                }
                let observed = observer.with_flags(|flags| {
                    flags.disposed.is_none() && flags.failed.is_none() && flags.observing_connected
                });
                let allowed = new_connection.session.as_ref().is_none_or(|session| {
                    [&*observer.function, &*observer.target].into_iter().all(
                        |(namespace, function)| {
                            engine.is_function_allowed(session, Some(namespace), function)
                        },
                    )
                });
                if observed && allowed && observer.observing_connection() != connection {
                    self.co_own(observer, connection, alias.clone(), false);
                }
            }
        }
        let used = used_up(&departed.shares);
        let mut given = Vec::new();
        for mut tombstone in self.tombstones.iter_mut() {
            if tombstone.connection == previous {
                tombstone.connection = connection;
                tombstone.heard = false;
                given.push((tombstone.until, tombstone.key().clone()));
            }
        }
        // The observers disposed shortly before `previous` closed get their
        // tombstones here, for the replay that follows.
        let until = Instant::now() + Duration::from_millis(self.config().observer_grace_ms);
        for (id, reason) in departed.disposed.into_iter().chain(used) {
            self.remember_tombstone(
                id.clone(),
                Tombstone {
                    connection,
                    reason,
                    until,
                    // `connection` heard nothing of these disposals.
                    heard: false,
                },
            );
            given.push((until, id));
        }
        // They go with this connection's own `Reattach` too.
        given.sort_unstable_by_key(|(until, _)| *until);
        self.tombstoned.remove(&previous);
        self.note_tombstones(connection, given);
        let mut moved = Vec::with_capacity(admitted.len());
        for observer in admitted {
            if let Some((hook, context)) = hook {
                let input = requested_registration_hook_input(&observer, context);
                let denied = registration_hook(engine, hook, connection, &observer.id, input)
                    .await
                    .is_none();
                if denied && observer.observing_connection() == connection {
                    self.dispose(
                        &observer,
                        observe_codes::FORBIDDEN,
                        "observer registration denied by the registration hook for the \
                         reconnected worker",
                    );
                    self.note_tombstone_of(connection, &observer.id);
                    continue;
                }
            }
            {
                // A replica observing the same finds it suspended or back,
                // not in between.
                let _gate = crate::engine::shares_its_name(new_connection)
                    .then(|| self.share_gate.lock().unwrap_or_else(|e| e.into_inner()));
                // A replica took it meanwhile: the replay joins that one.
                if observer.observing_connection() != connection {
                    continue;
                }
                self.update(&observer, |flags| {
                    flags.observing_connected = true;
                    flags.returning = true;
                });
            }
            moved.push(observer);
        }
        // Each function's owner let them go when the worker left; it hears
        // about them again, in creation order, and they go active on its ack.
        self.announce_returned(&moved);
        tracing::info!(
            previous = %previous,
            connection = %connection,
            observers = moved.len(),
            "Reattach: observers re-parented to the new connection"
        );
        true
    }

    /// `Reattach` after `previous`'s grace period ended: its observers are
    /// disposed, and the replay that follows on `connection` must not create
    /// them again with fresh counters (`max_fires`, `expires_in_ms`). Each one
    /// gets a tombstone on `connection`, so its replayed `observe` is answered
    /// with its disposal, as it would have been within the grace period.
    fn reattach_late(&self, previous: Uuid, token: &str, connection: Uuid) {
        let now = Instant::now();
        let Some((_, expired)) = self.expired.remove_if(&previous, |_, expired| {
            expired.until > now && expired.token.to_string() == token
        }) else {
            return;
        };
        let count = expired.disposed.len();
        let until = now + Duration::from_millis(self.config().observer_grace_ms);
        let mut given = Vec::with_capacity(count);
        for (id, reason) in expired.disposed {
            self.remember_tombstone(
                id.clone(),
                Tombstone {
                    connection,
                    reason,
                    until,
                    // `connection` heard nothing of these disposals.
                    heard: false,
                },
            );
            given.push((until, id));
        }
        self.note_tombstones(connection, given);
        tracing::info!(
            previous = %previous,
            connection = %connection,
            observers = count,
            "Reattach after the grace period: the observers stay disposed"
        );
    }

    /// Files the tombstone that `connection` holds for `id`, if it holds
    /// one (see [`Self::note_tombstones`]): that of an observer disposed as
    /// its `Reattach` moved it, before the connection observes with it.
    fn note_tombstone_of(&self, connection: Uuid, id: &str) {
        let Some(tombstone) = self
            .tombstones
            .get(id)
            .filter(|tombstone| tombstone.connection == connection)
            .map(|tombstone| (tombstone.until, tombstone.key().clone()))
        else {
            return;
        };
        self.note_tombstones(connection, [tombstone]);
    }

    /// Live observers, in any state but `disposed`.
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Fires counted so far by `id`, for tests and introspection.
    pub fn fires(&self, id: &str) -> Option<u64> {
        self.get(id).map(|o| o.fires.load(Ordering::Relaxed))
    }
}

fn unsupported(field: &str, value: &str) -> ErrorBody {
    reject(
        observe_codes::UNSUPPORTED,
        format!("`{field}` value `{value}` is not supported by this engine"),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::Ordering};

    use serde_json::Value;

    use super::super::{ObserversConfig, events::test_support};
    use crate::{
        engine::{Engine, EngineTrait, Handler, RegisterFunctionRequest},
        function::FunctionResult,
        protocol::{ObserverState, observe_codes},
    };

    fn engine_with_functions() -> Arc<Engine> {
        let engine = Arc::new(Engine::new());
        engine.observers.set_config(ObserversConfig {
            // The grace timer never fires on its own here.
            observer_grace_ms: 600_000,
            ..ObserversConfig::default()
        });
        for id in ["test::src", "test::dst"] {
            engine.register_function_handler(
                RegisterFunctionRequest {
                    function_id: id.to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                },
                Handler::new(|_: Value| async move { FunctionResult::Success(None) }),
            );
        }
        engine
    }

    fn state(engine: &Engine, id: &str) -> Option<ObserverState> {
        engine.observers.get(id).map(|o| o.state())
    }

    /// A worker's observers hold one copy of its name, and every observer
    /// one copy of the namespace `default`.
    #[tokio::test]
    async fn a_workers_observers_share_its_names() {
        let engine = engine_with_functions();
        let (named, _named_socket) = test_support::worker(&engine);
        engine.worker_registry.update_worker_metadata(
            &named.id,
            "node".to_string(),
            None,
            Some("named".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let (other, _other_socket) = test_support::worker(&engine);
        for (worker, id) in [(&named, "a"), (&named, "b"), (&other, "c")] {
            test_support::observe_request(
                &engine,
                worker,
                test_support::request(id, "test::src", "test::dst", None),
            )
            .await;
        }
        let names = |id: &str| engine.observers.get(id).unwrap().observing_names();
        let ((a_name, a_namespace), (b_name, b_namespace), (c_name, c_namespace)) =
            (names("a"), names("b"), names("c"));
        let (a_name, b_name) = (a_name.unwrap(), b_name.unwrap());
        assert_eq!(&*a_name, "named");
        assert!(Arc::ptr_eq(&a_name, &b_name), "one copy of the name");
        assert!(c_name.is_none());
        assert_eq!(&*a_namespace, crate::protocol::DEFAULT_NAMESPACE);
        assert!(Arc::ptr_eq(&a_namespace, &b_namespace));
        assert!(Arc::ptr_eq(&a_namespace, &c_namespace), "one `default`");
    }

    /// A refused `observe` leaves nothing in the engine (decision 56): its
    /// `observeresult` is its only answer, and an `unobserve` of its id from
    /// the same connection is ignored. It sends nothing, and the observer
    /// another connection holds under the id stays as it was.
    #[tokio::test]
    async fn a_refused_observe_stores_nothing_and_its_unobserve_is_ignored() {
        use crate::{engine::Outbound, protocol::Message};

        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (holder, _holder_socket) = test_support::worker(&engine);
        test_support::observe_request(
            &engine,
            &holder,
            test_support::request("held", "test::src", "test::dst", None),
        )
        .await;
        let (worker, mut socket) = test_support::worker(&engine);
        for (request, code) in [
            (
                test_support::request("refused", "", "test::dst", None),
                observe_codes::INVALID_ARGS,
            ),
            (
                test_support::request("held", "test::src", "test::dst", None),
                observe_codes::OBSERVER_ID_CONFLICT,
            ),
        ] {
            let id = request.id.clone();
            registry.observe(&engine, &worker, request).await;
            match socket.try_recv() {
                Ok(Outbound::Protocol(Message::ObserveResult {
                    id: answered,
                    state: ObserverState::Error,
                    error: Some(error),
                    ..
                })) => {
                    assert_eq!(answered, id);
                    assert_eq!(error.code, code);
                }
                _ => panic!("`{id}` answered with its refusal"),
            }
            registry.unobserve(worker.id, &id);
            assert!(socket.try_recv().is_err(), "nothing answers the unobserve");
        }

        assert!(registry.get("refused").is_none());
        assert!(registry.tombstones.get("refused").is_none());
        let held = registry.get("held").unwrap();
        assert_eq!(held.state(), ObserverState::Active);
        assert_eq!(held.observing_connection(), holder.id);
        assert!(registry.observing_for(worker.id).is_empty());
    }

    /// Everything `socket` received so far.
    fn received(
        socket: &mut tokio::sync::mpsc::Receiver<crate::engine::Outbound>,
    ) -> Vec<crate::protocol::Message> {
        let mut received = Vec::new();
        while let Ok(outbound) = socket.try_recv() {
            if let crate::engine::Outbound::Protocol(message) = outbound {
                received.push(message);
            }
        }
        received
    }

    /// A reattached worker replaying an observer the engine holds in `error`
    /// is refused with that error, the handle's last answer (decision 56):
    /// the engine disposes the observer as it answers, sends nothing more
    /// about it and leaves no tombstone, so the id is free at once.
    #[tokio::test]
    async fn a_replay_of_an_observer_in_error_is_refused_and_disposes_it() {
        use crate::protocol::{ErrorBody, Message};

        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (first, _first_socket) = test_support::worker(&engine);
        let request = test_support::request("obs", "test::src", "test::dst", None);
        test_support::observe_request(&engine, &first, request.clone()).await;
        registry.fail(
            &registry.get("obs").unwrap(),
            ErrorBody::new(observe_codes::OBSERVE_REJECTED, "rejected by its host"),
        );
        assert_eq!(state(&engine, "obs"), Some(ObserverState::Error));

        registry.connection_closed(first.id, first.reattach_token);
        let (second, mut socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, first.id, Some(&token), &second)
                .await
        );
        assert_eq!(state(&engine, "obs"), Some(ObserverState::Error));
        received(&mut socket);

        registry.observe(&engine, &second, request).await;
        match received(&mut socket).as_slice() {
            [
                Message::ObserveResult {
                    id,
                    state: ObserverState::Error,
                    error: Some(error),
                    ..
                },
            ] => {
                assert_eq!(id, "obs");
                assert_eq!(error.code, observe_codes::OBSERVE_REJECTED);
            }
            other => panic!("one refusal and nothing else, got {other:?}"),
        }
        assert!(registry.get("obs").is_none(), "disposed as it answered");
        assert!(registry.tombstones.get("obs").is_none());
        assert!(registry.observing_for(second.id).is_empty());
        registry.unobserve(second.id, "obs");
        assert!(received(&mut socket).is_empty(), "nothing answers it");

        let other = test_support::request("obs", "test::dst", "test::src", None);
        test_support::observe_request(&engine, &second, other).await;
        let observer = registry.get("obs").unwrap();
        assert_eq!(observer.observing_connection(), second.id);
        assert_eq!(observer.function.1, "test::dst");
    }

    /// An observer the engine disposes while its worker is connected frees
    /// its id on that connection, which heard the disposal: an `observe` of
    /// the id from it is a new observer (decision 56). A replay on a
    /// reattached connection is answered with the disposal, since the
    /// `disposed` may have been lost with the earlier connection, and that
    /// answer is the connection hearing it.
    #[tokio::test]
    async fn an_id_the_engine_disposed_is_free_on_the_connection_it_told() {
        use crate::protocol::Message;

        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (first, _first_socket) = test_support::worker(&engine);
        // Held across the reattach, which re-parents it.
        test_support::observe_request(
            &engine,
            &first,
            test_support::request("kept", "test::dst", "test::src", None),
        )
        .await;
        let request = test_support::request("obs", "test::src", "test::dst", None);
        for _ in 0..2 {
            test_support::observe_request(&engine, &first, request.clone()).await;
            registry.dispose(
                &registry.get("obs").unwrap(),
                observe_codes::EXPIRED,
                "the observer's expires_in_ms elapsed",
            );
            assert!(registry.get("obs").is_none());
            let tombstone = registry.tombstones.get("obs").unwrap();
            assert!(tombstone.connection == first.id && tombstone.heard);
        }

        registry.connection_closed(first.id, first.reattach_token);
        let (second, mut socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, first.id, Some(&token), &second)
                .await
        );
        received(&mut socket);
        registry.observe(&engine, &second, request).await;
        assert!(
            registry.get("obs").is_none(),
            "the replay did not create it"
        );
        match received(&mut socket).as_slice() {
            [
                Message::ObserveResult {
                    state: ObserverState::Disposed,
                    error: Some(error),
                    ..
                },
            ] => assert_eq!(error.code, observe_codes::EXPIRED),
            other => panic!("the disposal answers the replay, got {other:?}"),
        }
        assert!(registry.tombstones.get("obs").unwrap().heard);
    }

    /// A connection whose only observer the engine disposed holds no
    /// observer when it closes, and waits for its `Reattach` all the same:
    /// the `Reattach` moves the tombstone, which answers the replay, and a
    /// `Reattach` after the grace period finds the disposal in the expired
    /// record. A connection with neither observers nor tombstones leaves
    /// nothing behind when it closes.
    #[tokio::test]
    async fn a_connection_left_only_tombstones_waits_for_its_reattach() {
        use crate::protocol::Message;

        fn answered_max_fires(messages: &[Message]) {
            match messages {
                [
                    Message::ObserveResult {
                        state: ObserverState::Disposed,
                        error: Some(error),
                        ..
                    },
                ] => assert_eq!(error.code, observe_codes::MAX_FIRES),
                other => panic!("the disposal answers the replay, got {other:?}"),
            }
        }

        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (idle, _idle_socket) = test_support::worker(&engine);
        registry.connection_closed(idle.id, idle.reattach_token);
        assert!(registry.departed.is_empty());

        let (first, _first_socket) = test_support::worker(&engine);
        let request = test_support::request("obs", "test::src", "test::dst", None);
        test_support::observe_request(&engine, &first, request.clone()).await;
        registry.dispose(
            &registry.get("obs").unwrap(),
            observe_codes::MAX_FIRES,
            "the observer fired 1 times, its max_fires",
        );
        assert!(registry.observing_for(first.id).is_empty());
        registry.connection_closed(first.id, first.reattach_token);
        assert!(registry.departed.contains_key(&first.id));

        let (second, mut socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, first.id, Some(&token), &second)
                .await
        );
        received(&mut socket);
        registry.observe(&engine, &second, request.clone()).await;
        answered_max_fires(&received(&mut socket));
        assert!(registry.get("obs").is_none(), "the replay created nothing");

        registry.connection_closed(second.id, second.reattach_token);
        registry.grace_elapsed(second.id);
        let (third, mut socket) = test_support::worker(&engine);
        let token = second.reattach_token.to_string();
        assert!(
            !registry
                .reattach(&engine, second.id, Some(&token), &third)
                .await
        );
        received(&mut socket);
        registry.observe(&engine, &third, request).await;
        answered_max_fires(&received(&mut socket));
        assert!(registry.get("obs").is_none(), "the replay created nothing");

        assert!(registry.departed.is_empty());
        assert!(
            registry.tombstoned.len() == 1 && registry.tombstoned.contains_key(&third.id),
            "only the live connection given a tombstone is marked"
        );
    }

    /// An observer the engine disposed shortly before its connection closed
    /// is answered with its disposal after any `Reattach`: one within the
    /// grace period that comes after the observer's tombstone expired, and
    /// one after the grace period, from the expired record. The tombstone
    /// is made with a short grace period and the close starts a long one,
    /// so the order is the same whatever the timing.
    #[tokio::test]
    async fn an_observer_disposed_shortly_before_the_close_is_answered_after_any_reattach() {
        use std::time::{Duration, Instant};

        use crate::protocol::Message;

        for late in [false, true] {
            let engine = engine_with_functions();
            let registry = engine.observers.clone();
            let long = (*registry.config()).clone();
            registry.set_config(ObserversConfig {
                observer_grace_ms: 100,
                ..long.clone()
            });
            let (first, _first_socket) = test_support::worker(&engine);
            let request = test_support::request("obs", "test::src", "test::dst", None);
            test_support::observe_request(&engine, &first, request.clone()).await;
            registry.dispose(
                &registry.get("obs").unwrap(),
                observe_codes::MAX_FIRES,
                "the observer fired 1 times, its max_fires",
            );
            registry.set_config(long.clone());
            registry.connection_closed(first.id, first.reattach_token);
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                registry
                    .tombstones
                    .get("obs")
                    .is_some_and(|tombstone| tombstone.until <= Instant::now()),
                "the tombstone expired"
            );
            if late {
                registry.grace_elapsed(first.id);
                assert!(registry.expired.contains_key(&first.id));
            }

            let (second, mut socket) = test_support::worker(&engine);
            let token = first.reattach_token.to_string();
            assert_eq!(
                registry
                    .reattach(&engine, first.id, Some(&token), &second)
                    .await,
                !late
            );
            received(&mut socket);
            registry.observe(&engine, &second, request).await;
            match received(&mut socket).as_slice() {
                [
                    Message::ObserveResult {
                        state: ObserverState::Disposed,
                        error: Some(error),
                        ..
                    },
                ] => assert_eq!(error.code, observe_codes::MAX_FIRES, "late: {late}"),
                other => panic!("late {late}: the disposal answers the replay, got {other:?}"),
            }
            assert!(registry.get("obs").is_none(), "the replay created nothing");
        }
    }

    /// A connection that reattached and holds neither observers nor
    /// tombstones leaves nothing behind when it closes.
    #[tokio::test]
    async fn a_reattached_connection_holding_nothing_leaves_no_record() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (first, _first_socket) = test_support::worker(&engine);
        let request = test_support::request("obs", "test::src", "test::dst", None);
        test_support::observe_request(&engine, &first, request).await;
        registry.connection_closed(first.id, first.reattach_token);
        let (second, _second_socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, first.id, Some(&token), &second)
                .await
        );
        assert!(registry.tombstoned.is_empty(), "no tombstone moved");
        registry.unobserve(second.id, "obs");
        assert!(registry.get("obs").is_none());
        registry.connection_closed(second.id, second.reattach_token);
        assert!(registry.departed.is_empty());
        assert!(registry.tombstoned.is_empty());
    }

    /// A replayed `observe` racing a failure of its observer is answered in
    /// the order of the two (decision 56): failed first, the replay is
    /// refused with the error, after the `observerstatechanged` that told
    /// it, and the engine holds no observer under the id; answered first,
    /// the `observeresult` has the state before the failure, the failure
    /// follows it, and the engine holds the observer in `error`. Threads
    /// pause at random inside the replay.
    #[test]
    fn a_replay_racing_a_failure_is_answered_in_their_order() {
        use std::sync::Barrier;

        use super::super::interleave;
        use crate::{
            engine::Outbound,
            protocol::{ErrorBody, Message},
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let engine = runtime.block_on(async { engine_with_functions() });
        let registry = engine.observers.clone();
        let (worker, mut socket) = test_support::worker(&engine);
        for round in 0..300u64 {
            let id = format!("obs-{round}");
            let request = test_support::request(&id, "test::src", "test::dst", None);
            runtime.block_on(test_support::observe_request(
                &engine,
                &worker,
                request.clone(),
            ));
            while socket.try_recv().is_ok() {}
            let observer = registry.get(&id).unwrap();
            let barrier = Arc::new(Barrier::new(2));
            let replaying = {
                let (engine, worker, barrier) = (engine.clone(), worker.clone(), barrier.clone());
                let handle = runtime.handle().clone();
                std::thread::spawn(move || {
                    interleave::enable(0x9e37_79b9_7f4a_7c15 ^ (round + 1));
                    barrier.wait();
                    handle.block_on(engine.observers.observe(&engine, &worker, request));
                })
            };
            let failing = {
                let (registry, barrier) = (registry.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..(round % 64) {
                        std::hint::spin_loop();
                    }
                    registry.fail(
                        &observer,
                        ErrorBody::new(observe_codes::OBSERVE_REJECTED, "rejected by its host"),
                    );
                })
            };
            replaying.join().unwrap();
            failing.join().unwrap();
            let mut answers = Vec::new();
            while let Ok(Outbound::Protocol(message)) = socket.try_recv() {
                match message {
                    Message::ObserveResult { state, .. } => answers.push(("result", state)),
                    Message::ObserverStateChanged { state, .. } => answers.push(("changed", state)),
                    _ => {}
                }
            }
            match answers.as_slice() {
                [
                    ("changed", ObserverState::Error),
                    ("result", ObserverState::Error),
                ] => {
                    assert!(registry.get(&id).is_none(), "{id}: refused, so not held");
                }
                [("result", answered), ("changed", ObserverState::Error)]
                    if *answered != ObserverState::Error =>
                {
                    assert_eq!(state(&engine, &id), Some(ObserverState::Error), "{id}");
                }
                other => panic!("{id}: answered out of order: {other:?}"),
            }
        }
    }

    /// An `observe` handled while its connection is being torn down joins
    /// the connection's other observers: suspended, waiting for a reattach.
    #[tokio::test]
    async fn an_observe_racing_its_connections_teardown_is_suspended_with_it() {
        let engine = engine_with_functions();
        let (worker, _socket) = test_support::worker(&engine);
        worker
            .cleanup_claimed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        engine
            .observers
            .observe(
                &engine,
                &worker,
                test_support::request("obs", "test::src", "test::dst", None),
            )
            .await;
        assert_eq!(state(&engine, "obs"), Some(ObserverState::Suspended));
        assert_eq!(
            engine.observers.get("obs").unwrap().reason().unwrap().code,
            observe_codes::OBSERVER_DISCONNECTED
        );
    }

    /// A reattach and the end of the grace period exclude each other,
    /// whichever comes first.
    #[tokio::test]
    async fn a_reattach_and_the_grace_period_end_exclude_each_other() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (first, _first_socket) = test_support::worker(&engine);
        test_support::observe_request(
            &engine,
            &first,
            test_support::request("obs", "test::src", "test::dst", None),
        )
        .await;

        // Reattach first: the grace period ending late does nothing.
        registry.connection_closed(first.id, first.reattach_token);
        assert_eq!(state(&engine, "obs"), Some(ObserverState::Suspended));
        let (second, _second_socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, first.id, Some(&token), &second)
                .await
        );
        assert_eq!(state(&engine, "obs"), Some(ObserverState::Active));
        registry.grace_elapsed(first.id);
        assert_eq!(state(&engine, "obs"), Some(ObserverState::Active));
        assert_eq!(
            registry.get("obs").unwrap().observing().connection,
            second.id
        );

        // Grace first: a reattach that comes after finds nothing.
        registry.connection_closed(second.id, second.reattach_token);
        registry.grace_elapsed(second.id);
        assert!(registry.get("obs").is_none(), "disposed");
        let (third, _third_socket) = test_support::worker(&engine);
        let token = second.reattach_token.to_string();
        assert!(
            !registry
                .reattach(&engine, second.id, Some(&token), &third)
                .await
        );
    }

    /// A worker that reattaches after its grace period ended finds its
    /// observers disposed: its replay does not create them again with fresh
    /// counters. A wrong token neither learns that nor uses up the record.
    #[tokio::test]
    async fn a_late_reattach_keeps_the_observers_disposed() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (first, _first_socket) = test_support::worker(&engine);
        let mut request = test_support::request("obs", "test::src", "test::dst", None);
        request.max_fires = Some(3);
        test_support::observe_request(&engine, &first, request.clone()).await;
        registry.connection_closed(first.id, first.reattach_token);
        registry.grace_elapsed(first.id);
        assert!(registry.get("obs").is_none(), "disposed");

        let (intruder, _intruder_socket) = test_support::worker(&engine);
        assert!(
            !registry
                .reattach(&engine, first.id, Some("not-the-token"), &intruder)
                .await
        );
        assert!(
            registry
                .tombstones
                .get("obs")
                .is_none_or(|t| t.connection != intruder.id)
        );

        let (second, _second_socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        assert!(
            !registry
                .reattach(&engine, first.id, Some(&token), &second)
                .await,
            "nothing to re-parent"
        );
        registry.observe(&engine, &second, request).await;
        assert!(
            registry.get("obs").is_none(),
            "the replay did not create it"
        );
        let tombstone = registry.tombstones.get("obs").unwrap();
        assert_eq!(tombstone.connection, second.id);
        assert_eq!(tombstone.reason.code, observe_codes::OBSERVER_DISCONNECTED);
    }

    /// A worker's disconnect takes its observers out of their function's
    /// active set in one change: rebuilt from the observers it keeps when the
    /// worker had many of them, one observer at a time (`O(log n)` each) when
    /// it had a few. Either way what each suspension copies does not grow
    /// with the function's observers. The end of the grace period disposes
    /// each without copying any set. Rebuilding the set for each would copy
    /// every observer, 16 times as many at 4,000 as at 250.
    #[tokio::test]
    async fn a_workers_observers_leave_their_active_set_in_one_change() {
        use super::super::work;
        /// Slots copied per suspension and per disposal when a worker with
        /// `leaving` of a function's observers leaves, another worker holding
        /// `staying`.
        async fn per_observer(leaving: usize, staying: usize) -> (f64, f64) {
            let engine = engine_with_functions();
            engine.observers.set_config(ObserversConfig {
                observer_grace_ms: 600_000,
                max_per_connection: leaving.max(staying),
                max_per_function: leaving + staying,
                ..ObserversConfig::default()
            });
            let (worker, mut socket) = test_support::worker(&engine);
            let drain = tokio::spawn(async move { while socket.recv().await.is_some() {} });
            let (other, mut other_socket) = test_support::worker(&engine);
            let other_drain =
                tokio::spawn(async move { while other_socket.recv().await.is_some() {} });
            for i in 0..leaving.max(staying) {
                for (observing, count, prefix) in
                    [(&worker, leaving, "obs"), (&other, staying, "kept")]
                {
                    if i < count {
                        let id = format!("{prefix}-{i}");
                        let request = test_support::request(&id, "test::src", "test::dst", None);
                        engine.observers.observe(&engine, observing, request).await;
                    }
                }
            }
            let registry = engine.observers.clone();
            assert_eq!(
                registry.count_in_state(&ObserverState::Active),
                (leaving + staying) as i64
            );
            work::take();
            registry.connection_closed(worker.id, worker.reattach_token);
            let suspended = work::take();
            assert_eq!(
                registry.count_in_state(&ObserverState::Suspended),
                leaving as i64
            );
            let kept: Vec<String> = registry
                .watch("default", "test::src")
                .map(|set| set.observers.iter().map(|o| o.id.clone()).collect())
                .unwrap_or_default();
            let expected: Vec<String> = (0..staying).map(|i| format!("kept-{i}")).collect();
            assert_eq!(kept, expected, "the other worker's, in creation order");
            registry.grace_elapsed(worker.id);
            let disposed = work::take();
            assert_eq!(registry.len(), staying);
            drain.abort();
            other_drain.abort();
            (
                suspended as f64 / leaving as f64,
                disposed as f64 / leaving as f64,
            )
        }
        for (leaving_small, staying_small, leaving_large, staying_large) in [
            (250, 250, 4_000, 4_000),
            (8, 250, 8, 4_000),
            (250, 0, 4_000, 0),
        ] {
            let (small, small_disposed) = per_observer(leaving_small, staying_small).await;
            let (large, large_disposed) = per_observer(leaving_large, staying_large).await;
            assert!(
                large <= 3.0 * small.max(1.0) && large < 256.0,
                "slots copied per suspension: {small:.1} with {leaving_small} of {} observers, \
                 {large:.1} with {leaving_large} of {}",
                leaving_small + staying_small,
                leaving_large + staying_large,
            );
            assert_eq!((small_disposed, large_disposed), (0.0, 0.0));
        }
    }

    /// A worker's `observe` and `unobserve` cost `O(log n)` each in its
    /// function's `n` observers: neither scans them (to count them against
    /// `max_per_function`, or to find the one leaving), so what each copies
    /// is at most the nodes on one path of the function's active set, a few
    /// hundred slots, not its size. A scan of the function's observers on
    /// each would visit every one, 4,000 at 4,000.
    #[tokio::test]
    async fn a_workers_observe_and_unobserve_cost_log_n_each() {
        use super::super::work;
        async fn per_change(n: usize) -> (f64, f64) {
            let engine = engine_with_functions();
            engine.observers.set_config(ObserversConfig {
                observer_grace_ms: 600_000,
                max_per_connection: n,
                max_per_function: n,
                ..ObserversConfig::default()
            });
            let (worker, mut socket) = test_support::worker(&engine);
            let drain = tokio::spawn(async move { while socket.recv().await.is_some() {} });
            let registry = engine.observers.clone();
            work::take();
            for i in 0..n {
                let request =
                    test_support::request(&format!("obs-{i}"), "test::src", "test::dst", None);
                registry.observe(&engine, &worker, request).await;
            }
            let observed = work::take();
            assert_eq!(registry.count_in_state(&ObserverState::Active), n as i64);
            for i in 0..n {
                registry.unobserve(worker.id, &format!("obs-{i}"));
            }
            let unobserved = work::take();
            assert!(registry.is_empty());
            assert!(registry.watch("default", "test::src").is_none());
            drain.abort();
            (observed as f64 / n as f64, unobserved as f64 / n as f64)
        }
        let (small, small_unobserve) = per_change(250).await;
        let (large, large_unobserve) = per_change(4_000).await;
        assert!(
            small < 256.0 && large < 256.0,
            "slots per observe: {small:.1} with 250 observers, {large:.1} with 4,000"
        );
        assert!(
            small_unobserve < 256.0 && large_unobserve < 256.0,
            "slots per unobserve: {small_unobserve:.1} with 250 observers, \
             {large_unobserve:.1} with 4,000"
        );
    }

    /// What the connection and target indexes hold that is not a live
    /// observer under its own connection and target.
    fn stale_index_entries(registry: &super::ObserverRegistry) -> Vec<String> {
        let live = |held: &super::Held| {
            registry
                .by_id
                .get(&held.0.id)
                .is_some_and(|current| Arc::ptr_eq(&current.key().0, &held.0))
        };
        let mut stale = Vec::new();
        for entry in registry.by_connection.iter() {
            for held in entry.value() {
                if !live(held) || held.0.observing_connection() != *entry.key() {
                    stale.push(format!("{} under connection {}", held.0.id, entry.key()));
                }
            }
        }
        for entry in registry.by_target.iter() {
            for held in entry.value() {
                if !live(held) || held.0.target != *entry.key() {
                    stale.push(format!("{} under target {}", held.0.id, entry.key().1));
                }
            }
        }
        let indexed: usize = registry.by_connection.iter().map(|e| e.value().len()).sum();
        if indexed != registry.len() {
            stale.push(format!(
                "{indexed} observers by connection, {} by id",
                registry.len()
            ));
        }
        stale
    }

    /// Every connection and target index entry is a live observer under its
    /// own connection and target, whatever lands between an observer's
    /// publish and its disposal. Two threads create observers under fresh
    /// ids, each on one of two targets, pausing at random inside publish;
    /// two others dispose of the newest ones as soon as they appear. A stale
    /// entry under a connection would count against `max_per_connection` for
    /// good; one under a target could make an observer that holds the id
    /// later, on another target, available.
    #[test]
    fn index_entries_are_live_observers_under_random_interleavings() {
        use std::sync::atomic::{AtomicBool, AtomicU64};

        use super::super::Deliver;
        use super::super::{EngineObserver, interleave};
        use crate::protocol::DEFAULT_NAMESPACE;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let engine = Arc::new(Engine::new());
        let _source = test_support::capture(&engine, "test::src");
        let _targets = [
            test_support::capture(&engine, "test::dst-0"),
            test_support::capture(&engine, "test::dst-1"),
        ];
        let next = Arc::new(AtomicU64::new(0));
        let creating = Arc::new(AtomicBool::new(true));
        let creators: Vec<_> = (0..2u64)
            .map(|thread| {
                let (engine, next) = (engine.clone(), next.clone());
                let handle = runtime.handle().clone();
                std::thread::spawn(move || {
                    let _entered = handle.enter();
                    interleave::enable(0x2545_f491_4f6c_dd1d ^ (thread + 1));
                    for _ in 0..2_500 {
                        let n = next.fetch_add(1, Ordering::AcqRel);
                        let _ = engine.observers.observe_as_engine(EngineObserver {
                            id: format!("race-{n}"),
                            function: (DEFAULT_NAMESPACE.into(), "test::src".into()),
                            args: serde_json::json!({}),
                            filters: None,
                            target: (DEFAULT_NAMESPACE.into(), format!("test::dst-{}", n % 2)),
                            deliver: Deliver::Input,
                            metadata: None,
                        });
                    }
                })
            })
            .collect();
        let disposers: Vec<_> = (0..2u64)
            .map(|thread| {
                let (engine, next, creating) = (engine.clone(), next.clone(), creating.clone());
                std::thread::spawn(move || {
                    while creating.load(Ordering::Acquire) {
                        let newest = next.load(Ordering::Acquire);
                        for back in 1..=2 {
                            if let Some(n) = newest.checked_sub(back + thread) {
                                engine.observers.unobserve_as_engine(&format!("race-{n}"));
                            }
                        }
                        std::thread::yield_now();
                    }
                })
            })
            .collect();
        for thread in creators {
            thread.join().unwrap();
        }
        creating.store(false, Ordering::Release);
        for thread in disposers {
            thread.join().unwrap();
        }
        let registry = &engine.observers;
        let stale = stale_index_entries(registry);
        assert!(stale.is_empty(), "stale index entries: {stale:?}");
        for n in 0..next.load(Ordering::Acquire) {
            registry.unobserve_as_engine(&format!("race-{n}"));
        }
        assert!(registry.is_empty());
        assert!(registry.by_connection.is_empty(), "nothing by connection");
        assert!(registry.by_target.is_empty(), "nothing by target");
    }

    /// An engine whose observers wait `grace_ms` for their worker, with one
    /// active observer `obs` of `test::src` from the returned worker. The
    /// drop-export task runs: the worker's `observe` started it.
    async fn observing_with_grace(
        grace_ms: u64,
    ) -> (
        Arc<Engine>,
        crate::worker_connections::WorkerConnection,
        tokio::sync::mpsc::Receiver<crate::engine::Outbound>,
    ) {
        let engine = engine_with_functions();
        engine.observers.set_config(ObserversConfig {
            observer_grace_ms: grace_ms,
            ..(*engine.observers.config()).clone()
        });
        let (worker, socket) = test_support::worker(&engine);
        test_support::observe_request(
            &engine,
            &worker,
            test_support::request("obs", "test::src", "test::dst", None),
        )
        .await;
        assert!(engine.observers.drop_export.load(Ordering::Acquire));
        (engine, worker, socket)
    }

    /// The drop-export task ends a grace period at its deadline, longer than
    /// the task's interval or shorter: the disconnect starts no timer of its
    /// own.
    #[tokio::test(start_paused = true)]
    async fn the_drop_export_task_ends_a_grace_period_at_its_deadline() {
        use std::time::Duration;
        for grace_ms in [30_000, 100] {
            let (engine, worker, _socket) = observing_with_grace(grace_ms).await;
            let registry = engine.observers.clone();
            registry.connection_closed(worker.id, worker.reattach_token);
            assert!(
                registry
                    .departed
                    .get(&worker.id)
                    .is_some_and(|departed| departed.timer.is_none()),
                "no timer of its own"
            );
            tokio::time::sleep(Duration::from_millis(grace_ms - 1)).await;
            assert_eq!(state(&engine, "obs"), Some(ObserverState::Suspended));
            tokio::time::sleep(Duration::from_millis(2)).await;
            assert!(
                registry.get("obs").is_none(),
                "disposed after {grace_ms} ms"
            );
            assert!(registry.departed.is_empty());
        }
    }

    /// A second close of a connection starts a grace period of its own: the
    /// first one's deadline passes with the observers still suspended,
    /// whether the drop-export task or the connection's own timer ends it.
    #[tokio::test(start_paused = true)]
    async fn a_second_close_starts_a_grace_period_of_its_own() {
        use std::time::Duration;
        for swept in [true, false] {
            let (engine, worker, _socket) = observing_with_grace(300).await;
            let registry = engine.observers.clone();
            if !swept {
                registry.drop_export.store(false, Ordering::Release);
            }
            registry.connection_closed(worker.id, worker.reattach_token);
            tokio::time::sleep(Duration::from_millis(200)).await;
            registry.connection_closed(worker.id, worker.reattach_token);
            assert_eq!(
                registry
                    .departed
                    .get(&worker.id)
                    .is_some_and(|departed| departed.timer.is_some()),
                !swept
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert_eq!(state(&engine, "obs"), Some(ObserverState::Suspended));
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(registry.get("obs").is_none(), "disposed");
        }
    }

    /// A worker that reattaches within its grace period keeps its observers
    /// past the deadline, whether the drop-export task or the connection's
    /// own timer would have ended it.
    #[tokio::test(start_paused = true)]
    async fn a_reattach_within_the_grace_period_outlives_its_deadline() {
        use std::time::Duration;
        for swept in [true, false] {
            let (engine, first, _first_socket) = observing_with_grace(100).await;
            let registry = engine.observers.clone();
            if !swept {
                registry.drop_export.store(false, Ordering::Release);
            }
            registry.connection_closed(first.id, first.reattach_token);
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (second, _second_socket) = test_support::worker(&engine);
            let token = first.reattach_token.to_string();
            assert!(
                registry
                    .reattach(&engine, first.id, Some(&token), &second)
                    .await
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(state(&engine, "obs"), Some(ObserverState::Active));
            assert_eq!(
                registry.get("obs").unwrap().observing().connection,
                second.id
            );
        }
    }

    /// A drop-export task whose runtime shuts down before polling it ends
    /// all the same: the next `observe`, on another runtime, starts the task
    /// again, and it ends the grace period of a disconnect there.
    #[test]
    fn a_drop_export_task_dropped_unpolled_leaves_the_next_observe_to_start_one() {
        use std::time::Duration;
        let first = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let engine = {
            let _entered = first.enter();
            crate::workers::observability::metrics::ensure_default_meter();
            let engine = engine_with_functions();
            engine.observers.remember_runtime();
            assert!(engine.observers.drop_export.load(Ordering::Acquire));
            engine
        };
        drop(first);
        assert!(!engine.observers.drop_export.load(Ordering::Acquire));
        engine.observers.set_config(ObserversConfig {
            observer_grace_ms: 100,
            ..(*engine.observers.config()).clone()
        });
        let second = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        second.block_on(async {
            let (worker, _socket) = test_support::worker(&engine);
            test_support::observe_request(
                &engine,
                &worker,
                test_support::request("obs", "test::src", "test::dst", None),
            )
            .await;
            assert!(engine.observers.drop_export.load(Ordering::Acquire));
            engine
                .observers
                .connection_closed(worker.id, worker.reattach_token);
            assert!(
                engine
                    .observers
                    .departed
                    .get(&worker.id)
                    .is_some_and(|departed| departed.timer.is_none()),
                "the task ends it"
            );
            tokio::time::sleep(Duration::from_millis(101)).await;
            assert!(engine.observers.get("obs").is_none(), "disposed");
            assert!(engine.observers.departed.is_empty());
        });
    }

    /// A function whose last active observer leaves stays in the routed
    /// view, found by nobody: the view is not copied, and the function's
    /// next active observer takes the same entry. A copy of the view, when
    /// another function joins it, leaves the function out.
    #[tokio::test]
    async fn a_function_without_active_observers_keeps_its_routed_entry_unfound() {
        use crate::function::FunctionKey;
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let entry = |function: &str| {
            let key = &("default", function) as &dyn FunctionKey;
            registry.routed.load(key).get(key).cloned()
        };
        let src = &("default", "test::src") as &dyn FunctionKey;
        let (first, _first_socket) = test_support::worker(&engine);
        test_support::observe_request(
            &engine,
            &first,
            test_support::request("obs", "test::src", "test::dst", None),
        )
        .await;
        let held = entry("test::src").expect("in the view");
        let view = registry.routed.load_full(src);

        registry.connection_closed(first.id, first.reattach_token);
        assert!(
            Arc::ptr_eq(&registry.routed.load_full(src), &view),
            "not copied"
        );
        assert!(!registry.is_observed("default", "test::src"));
        assert!(registry.watch("default", "test::src").is_none());
        assert!(matches!(
            registry.route("default", "test::src", None),
            Ok(None)
        ));
        assert!(!registry.hosts_privately("default", "test::src", first.id));
        assert_eq!(registry.routed_live.load(Ordering::Acquire), 0);

        let (second, _second_socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, first.id, Some(&token), &second)
                .await
        );
        assert_eq!(state(&engine, "obs"), Some(ObserverState::Active));
        assert!(
            Arc::ptr_eq(&registry.routed.load_full(src), &view),
            "not copied"
        );
        assert!(Arc::ptr_eq(&entry("test::src").unwrap(), &held));
        assert!(registry.is_observed("default", "test::src"));
        assert_eq!(registry.routed_live.load(Ordering::Acquire), 1);

        registry.unobserve(second.id, "obs");
        test_support::observe_request(
            &engine,
            &second,
            test_support::request("back", "test::dst", "test::src", None),
        )
        .await;
        // A copy of its shard leaves it out; another shard's copy leaves it
        // as it is, found by nobody.
        let dst = &("default", "test::dst") as &dyn FunctionKey;
        if super::super::owner::RoutedShards::shard_index(src)
            == super::super::owner::RoutedShards::shard_index(dst)
        {
            assert!(entry("test::src").is_none(), "left out of the copy");
            assert_eq!(registry.routed.len(), 1);
        } else {
            assert!(entry("test::src").is_some_and(|held| !held.is_live()));
            assert_eq!(registry.routed.len(), 2);
        }
        assert!(!registry.is_observed("default", "test::src"));
        assert!(registry.is_observed("default", "test::dst"));
        assert_eq!(registry.routed_live.load(Ordering::Acquire), 1);
    }

    /// With `disposed_retention_ms: 0` nothing is remembered past the grace
    /// period: a late replay creates the observer again, as after an engine
    /// restart.
    #[tokio::test]
    async fn without_retention_a_late_replay_creates_the_observer_again() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        registry.set_config(ObserversConfig {
            disposed_retention_ms: 0,
            ..(*registry.config()).clone()
        });
        let (first, _first_socket) = test_support::worker(&engine);
        let request = test_support::request("obs", "test::src", "test::dst", None);
        test_support::observe_request(&engine, &first, request.clone()).await;
        registry.connection_closed(first.id, first.reattach_token);
        registry.grace_elapsed(first.id);

        let (second, _second_socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        registry
            .reattach(&engine, first.id, Some(&token), &second)
            .await;
        test_support::observe_request(&engine, &second, request).await;
        assert_eq!(
            registry.get("obs").unwrap().observing().connection,
            second.id
        );
    }

    // ── Replicas (`worker_name_conflict: share`) ────────────────────────

    /// A replica named `api` (`worker_name_conflict: share`, no RBAC).
    async fn replica(
        engine: &Arc<Engine>,
    ) -> (
        crate::worker_connections::WorkerConnection,
        tokio::sync::mpsc::Receiver<crate::engine::Outbound>,
    ) {
        let (worker, socket) = crate::engine::tests::named_connection(
            engine,
            "api",
            crate::workers::worker::WorkerNameConflict::Share,
            None,
        )
        .await;
        assert!(worker.features.set(&["observe.capture".to_string()]));
        (worker, socket)
    }

    /// A replica whose SDK does not speak observe was to host the function,
    /// and another one did before the engine got to say so: what was
    /// announced to that one stands. Before, its observers went back to
    /// `pending`, with nothing left to announce them.
    #[tokio::test]
    async fn a_host_passed_late_leaves_the_next_ones_observers() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (late, _late_socket) = replica(&engine).await;
        let (host, _host_socket) = crate::engine::tests::named_connection(
            &engine,
            "api",
            crate::workers::worker::WorkerNameConflict::Share,
            None,
        )
        .await;
        assert!(host.features.set(&["observe.v1".to_string()]));
        crate::engine::tests::register(&engine, &host, "test::replicated").await;
        let (watcher, _socket) = test_support::worker(&engine);
        let request = test_support::request("obs", "test::replicated", "test::dst", None);
        registry.observe(&engine, &watcher, request).await;
        let active = || registry.get("obs").unwrap().is_active();
        assert!(!active(), "it waits for the ack of its host");
        registry.observer_ack(
            host.id,
            "default",
            "test::replicated",
            None,
            "obs",
            u64::MAX,
            None,
        );
        assert!(active());

        registry.host_passed(&engine, &late, "default", "test::replicated");
        assert!(active(), "its host is still the one that acked it");
    }

    /// `test::hosted`, hosted by a connection of its own: an observer of it
    /// is one replicas share.
    async fn hosted(
        engine: &Arc<Engine>,
    ) -> (
        crate::worker_connections::WorkerConnection,
        tokio::sync::mpsc::Receiver<crate::engine::Outbound>,
    ) {
        let (host, socket) = test_support::worker_with(engine, &[]);
        crate::engine::tests::register(engine, &host, "test::hosted").await;
        (host, socket)
    }

    /// A replica whose connection began its teardown does not become an
    /// owner of the observer its replicas share, under its id or another.
    /// Before, it did, after its `connection_closed` had run, and nothing
    /// took the observer from it.
    #[tokio::test]
    async fn a_closing_replica_does_not_join_a_shared_observer() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (_host, _host_socket) = hosted(&engine).await;
        let (first, _first_socket) = replica(&engine).await;
        let request = test_support::request("obs", "test::hosted", "test::dst", None);
        test_support::observe_request(&engine, &first, request.clone()).await;
        // Their `connection_closed` ran: nothing follows that would take
        // the observer from them.
        for id in ["obs", "obs-twin"] {
            let (closing, _closing_socket) = replica(&engine).await;
            closing.cleanup_claimed.store(true, Ordering::SeqCst);
            registry.connection_closed(closing.id, closing.reattach_token);
            registry
                .observe(
                    &engine,
                    &closing,
                    test_support::request(id, "test::hosted", "test::dst", None),
                )
                .await;
            assert_eq!(registry.owning_connections("obs"), vec![first.id], "{id}");
            assert!(
                registry
                    .aliases
                    .get(&(closing.id, id.to_string()))
                    .is_none(),
                "{id}"
            );
        }
    }

    /// Connections that do not share (`wait`, `reject`) unobserve and close
    /// without the gate the replicas' shares take. Before, every connection
    /// took it.
    #[test]
    fn a_connection_that_does_not_share_takes_no_share_gate() {
        use crate::workers::worker::WorkerNameConflict::{Reject, Wait};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        for conflict in [Wait, Reject] {
            let engine = runtime.block_on(async { engine_with_functions() });
            let registry = engine.observers.clone();
            let (worker, _socket) = runtime.block_on(async {
                let (worker, socket) =
                    crate::engine::tests::named_connection(&engine, "solo", conflict, None).await;
                assert!(worker.features.set(&["observe.capture".to_string()]));
                (worker, socket)
            });
            for id in ["obs-1", "obs-2"] {
                runtime.block_on(test_support::observe_request(
                    &engine,
                    &worker,
                    test_support::request(id, "test::src", "test::dst", None),
                ));
            }
            let gate = registry.share_gate.lock().unwrap();
            let closing = {
                let registry = registry.clone();
                let (id, token) = (worker.id, worker.reattach_token);
                std::thread::spawn(move || {
                    registry.unobserve(id, "obs-1");
                    registry.connection_closed(id, token);
                })
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !closing.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let finished = closing.is_finished();
            drop(gate);
            closing.join().unwrap();
            assert!(finished, "{conflict:?}: waited for the share gate");
        }
    }

    /// A replica unobserving the observer it alone owns disposes of it
    /// while another replica observes the same spec: the other one ends up
    /// with an observer that lives, never an owner of the disposed one.
    /// Threads pause at random inside the unobserve.
    #[test]
    fn a_replica_does_not_join_an_observer_being_disposed() {
        use std::sync::Barrier;

        use super::super::interleave;
        use crate::{engine::Outbound, protocol::Message};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let engine = runtime.block_on(async { engine_with_functions() });
        let registry = engine.observers.clone();
        let (_host, _host_socket) = runtime.block_on(hosted(&engine));
        let (leaving, _leaving_socket) = runtime.block_on(replica(&engine));
        let (joining, mut socket) = runtime.block_on(replica(&engine));
        for round in 0..300u64 {
            let leaving_id = format!("obs-{round}");
            let joining_id = format!("twin-{round}");
            // A spec of this round only.
            let filters = Some(serde_json::json!({ "input.round": { "$eq": round } }));
            runtime.block_on(test_support::observe_request(
                &engine,
                &leaving,
                test_support::request(&leaving_id, "test::hosted", "test::dst", filters.clone()),
            ));
            while socket.try_recv().is_ok() {}
            let barrier = Arc::new(Barrier::new(2));
            let unobserving = {
                let (registry, barrier, id) =
                    (registry.clone(), barrier.clone(), leaving_id.clone());
                let connection = leaving.id;
                std::thread::spawn(move || {
                    interleave::enable(0x51_7cc1_b727_220a ^ (round + 1));
                    barrier.wait();
                    registry.unobserve(connection, &id);
                })
            };
            let observing = {
                let (engine, joining, barrier) = (engine.clone(), joining.clone(), barrier.clone());
                let handle = runtime.handle().clone();
                let request =
                    test_support::request(&joining_id, "test::hosted", "test::dst", filters);
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..(round % 32) {
                        std::hint::spin_loop();
                    }
                    handle.block_on(engine.observers.observe(&engine, &joining, request));
                })
            };
            unobserving.join().unwrap();
            observing.join().unwrap();
            let mut active = false;
            while let Ok(Outbound::Protocol(message)) = socket.try_recv() {
                if let Message::ObserveResult { state, .. } = message {
                    active = state != ObserverState::Error && state != ObserverState::Disposed;
                }
            }
            if !active {
                continue;
            }
            let observed = registry
                .aliases
                .get(&(joining.id, joining_id.clone()))
                .map(|shared| shared.clone())
                .unwrap_or_else(|| joining_id.clone());
            assert!(
                registry
                    .get(&observed)
                    .is_some_and(|observer| observer.with_flags(|flags| flags.disposed.is_none())),
                "{joining_id}: answered {observed} active, which is disposed"
            );
            registry.unobserve(joining.id, &joining_id);
        }
    }

    /// A replica coming back (`Reattach`) owns again the observers it
    /// shared: the same observer, not a later one under its id. Before, it
    /// joined whatever observer had the id, whatever its spec.
    #[tokio::test]
    async fn a_reattach_takes_back_only_the_observer_it_shared() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (_host, _host_socket) = hosted(&engine).await;
        let (keeper, _keeper_socket) = replica(&engine).await;
        let (away, _away_socket) = replica(&engine).await;
        test_support::observe_request(
            &engine,
            &keeper,
            test_support::request("obs", "test::hosted", "test::dst", None),
        )
        .await;
        registry
            .observe(
                &engine,
                &away,
                test_support::request("obs-away", "test::hosted", "test::dst", None),
            )
            .await;
        assert_eq!(registry.owning_connections("obs").len(), 2);
        registry.connection_closed(away.id, away.reattach_token);
        // The observer it shared goes; another one takes its id.
        registry.unobserve(keeper.id, "obs");
        assert!(registry.get("obs").is_none());
        test_support::observe_request(
            &engine,
            &keeper,
            test_support::request(
                "obs",
                "test::hosted",
                "test::dst",
                Some(serde_json::json!({ "input.kind": { "$eq": "other" } })),
            ),
        )
        .await;

        let (back, _back_socket) = replica(&engine).await;
        let token = away.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, away.id, Some(&token), &back)
                .await
        );
        assert_eq!(registry.owning_connections("obs"), vec![keeper.id]);
        assert!(
            registry
                .aliases
                .get(&(back.id, "obs-away".to_string()))
                .is_none()
        );
    }

    /// A replica coming back (`Reattach`) on a connection whose teardown
    /// began owns none of the observers it shared: its `connection_closed`
    /// ran, and nothing would take them from it. Before, it owned them.
    #[tokio::test]
    async fn a_reattach_on_a_closing_connection_takes_back_no_share() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (_host, _host_socket) = hosted(&engine).await;
        let (keeper, _keeper_socket) = replica(&engine).await;
        let (away, _away_socket) = replica(&engine).await;
        let request = test_support::request("obs", "test::hosted", "test::dst", None);
        test_support::observe_request(&engine, &keeper, request).await;
        registry
            .observe(
                &engine,
                &away,
                test_support::request("obs-away", "test::hosted", "test::dst", None),
            )
            .await;
        registry.connection_closed(away.id, away.reattach_token);

        let (back, _back_socket) = replica(&engine).await;
        back.cleanup_claimed.store(true, Ordering::SeqCst);
        registry.connection_closed(back.id, back.reattach_token);
        let token = away.reattach_token.to_string();
        registry
            .reattach(&engine, away.id, Some(&token), &back)
            .await;
        assert_eq!(registry.owning_connections("obs"), vec![keeper.id]);
        assert!(
            registry
                .aliases
                .get(&(back.id, "obs-away".to_string()))
                .is_none()
        );
    }

    /// A replica coming back (`Reattach`) owns again the observers it shared
    /// only when the listener's observer registration hook lets it, as for
    /// its own observers. Before, the shares skipped the hook.
    #[tokio::test]
    async fn a_reattach_takes_back_a_share_only_past_the_registration_hook() {
        use std::sync::atomic::AtomicBool;

        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let allow = Arc::new(AtomicBool::new(true));
        {
            let allow = allow.clone();
            engine.register_function_handler(
                RegisterFunctionRequest {
                    function_id: "test::observer-hook".to_string(),
                    description: None,
                    request_format: None,
                    response_format: None,
                    metadata: None,
                },
                Handler::new(move |_: Value| {
                    let allow = allow.load(Ordering::SeqCst);
                    async move { FunctionResult::Success(allow.then(|| serde_json::json!({}))) }
                }),
            );
        }
        let hooked = |engine: &Arc<Engine>| {
            let engine = engine.clone();
            async move {
                let (worker, socket) = crate::engine::tests::named_connection_with(
                    &engine,
                    "api",
                    crate::workers::worker::WorkerNameConflict::Share,
                    Some("tenant"),
                    Some("test::observer-hook"),
                )
                .await;
                assert!(worker.features.set(&["observe.capture".to_string()]));
                (worker, socket)
            }
        };
        let (_host, _host_socket) = hosted(&engine).await;
        let (keeper, _keeper_socket) = hooked(&engine).await;
        let (away, _away_socket) = hooked(&engine).await;
        test_support::observe_request(
            &engine,
            &keeper,
            test_support::request("obs", "test::hosted", "test::dst", None),
        )
        .await;
        registry
            .observe(
                &engine,
                &away,
                test_support::request("obs-away", "test::hosted", "test::dst", None),
            )
            .await;
        assert_eq!(registry.owning_connections("obs").len(), 2);
        registry.connection_closed(away.id, away.reattach_token);

        allow.store(false, Ordering::SeqCst);
        let (back, _back_socket) = hooked(&engine).await;
        let token = away.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, away.id, Some(&token), &back)
                .await
        );
        assert_eq!(registry.owning_connections("obs"), vec![keeper.id]);
        assert!(
            registry
                .aliases
                .get(&(back.id, "obs-away".to_string()))
                .is_none()
        );
    }

    /// Two replicas of one worker, `first` observing `request` as `obs` and
    /// `second` sharing it as `obs-2`, both gone: `second` first.
    async fn both_gone(
        engine: &Arc<Engine>,
        request: impl Fn(&str) -> super::ObserveRequest,
    ) -> [crate::worker_connections::WorkerConnection; 2] {
        let registry = engine.observers.clone();
        let (first, _first_socket) = replica(engine).await;
        let (second, _second_socket) = replica(engine).await;
        test_support::observe_request(engine, &first, request("obs")).await;
        registry.observe(engine, &second, request("obs-2")).await;
        assert_eq!(registry.owning_connections("obs").len(), 2);
        registry.connection_closed(second.id, second.reattach_token);
        registry.connection_closed(first.id, first.reattach_token);
        assert_eq!(state(engine, "obs"), Some(ObserverState::Suspended));
        [first, second]
    }

    /// `gone` comes back on a new connection.
    async fn back(
        engine: &Arc<Engine>,
        gone: &crate::worker_connections::WorkerConnection,
    ) -> (
        crate::worker_connections::WorkerConnection,
        tokio::sync::mpsc::Receiver<crate::engine::Outbound>,
    ) {
        let (back, socket) = replica(engine).await;
        let token = gone.reattach_token.to_string();
        engine
            .observers
            .reattach(engine, gone.id, Some(&token), &back)
            .await;
        (back, socket)
    }

    /// Every replica dropped at once: whichever is back first observes with
    /// the observer they shared, and the others own it again. Before, one
    /// back before the last to leave made an observer of its own, and both
    /// ran: a cron tick ran twice. And its creator, back first, left it to
    /// nobody when it left again.
    #[tokio::test]
    async fn replicas_back_in_any_order_share_the_observer_they_had() {
        let request = |id: &str| test_support::request(id, "test::hosted", "test::dst", None);
        for second_first in [true, false] {
            let engine = engine_with_functions();
            let registry = engine.observers.clone();
            let (_host, _host_socket) = hosted(&engine).await;
            let mut gone = both_gone(&engine, request)
                .await
                .into_iter()
                .zip(["obs", "obs-2"])
                .collect::<Vec<_>>();
            if second_first {
                gone.reverse();
            }
            let shared = registry.get("obs").unwrap();
            let mut owners = Vec::new();
            let mut sockets = Vec::new();
            for (replica, id) in gone {
                let (back, socket) = back(&engine, &replica).await;
                registry.observe(&engine, &back, request(id)).await;
                owners.push(back.id);
                sockets.push(socket);
            }
            assert!(Arc::ptr_eq(&registry.get("obs").unwrap(), &shared));
            assert!(registry.get("obs-2").is_none(), "an observer of its own");
            let mut owning = registry.owning_connections("obs");
            owning.sort_unstable();
            owners.sort_unstable();
            assert_eq!(owning, owners);
            assert_eq!(shared.state(), ObserverState::Active);
            // The first one back leaves it to the other.
            let left = registry.owning_connections("obs")[0];
            registry.connection_closed(left, uuid::Uuid::new_v4());
            assert_eq!(shared.state(), ObserverState::Active);
            assert_eq!(registry.owning_connections("obs").len(), 1);
        }
    }

    /// A new replica observing what one that is away left behind takes it,
    /// with its counters; the one away owns it again once back. Before, each
    /// had its own, and both ran. The grace period of the one away disposes
    /// of nothing it no longer observes.
    #[tokio::test]
    async fn a_new_replica_takes_the_observer_left_behind() {
        let request = |id: &str| test_support::request(id, "test::hosted", "test::dst", None);
        for returns in [true, false] {
            let engine = engine_with_functions();
            let registry = engine.observers.clone();
            let (_host, _host_socket) = hosted(&engine).await;
            let (away, _away_socket) = replica(&engine).await;
            test_support::observe_request(&engine, &away, request("obs")).await;
            registry.connection_closed(away.id, away.reattach_token);

            let (new, _new_socket) = replica(&engine).await;
            registry.observe(&engine, &new, request("obs-new")).await;
            assert!(registry.get("obs-new").is_none(), "an observer of its own");
            assert_eq!(registry.owning_connections("obs"), vec![new.id]);
            assert_eq!(state(&engine, "obs"), Some(ObserverState::Active));
            if returns {
                let (back, _back_socket) = back(&engine, &away).await;
                registry.observe(&engine, &back, request("obs")).await;
                assert_eq!(registry.owning_connections("obs"), vec![new.id, back.id]);
            } else {
                registry.grace_elapsed(away.id);
            }
            assert_eq!(state(&engine, "obs"), Some(ObserverState::Active));
        }
    }

    /// The same under an id their code fixed: the one that comes back last
    /// shares it. Before, its replay was answered with the disposal of the
    /// observer the first one had replaced, and it observed nothing.
    #[tokio::test]
    async fn replicas_back_under_one_fixed_id_share_it() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (_host, _host_socket) = hosted(&engine).await;
        let fixed = |_: &str| test_support::request("obs", "test::hosted", "test::dst", None);
        let [first, second] = both_gone(&engine, fixed).await;
        let (second, _second_socket) = back(&engine, &second).await;
        registry.observe(&engine, &second, fixed("")).await;
        let (first, _first_socket) = back(&engine, &first).await;
        registry.observe(&engine, &first, fixed("")).await;
        assert_eq!(
            registry.owning_connections("obs"),
            vec![second.id, first.id]
        );
    }

    /// A shared observer used up while one of its replicas was away, or gone
    /// without the engine knowing yet, stays disposed for that one, back
    /// within the grace period or after it.
    /// Before, its replay made the observer again, with fresh counters: a
    /// `max_fires: 1` observer ran twice.
    #[tokio::test]
    async fn an_observer_used_up_while_a_replica_was_away_stays_disposed() {
        let request = |id: &str| super::ObserveRequest {
            max_fires: Some(1),
            ..test_support::request(id, "test::hosted", "test::dst", None)
        };
        for (closes_first, late) in [(true, false), (true, true), (false, false), (false, true)] {
            let engine = engine_with_functions();
            let registry = engine.observers.clone();
            let (_host, _host_socket) = hosted(&engine).await;
            let (keeper, _keeper_socket) = replica(&engine).await;
            let (away, _away_socket) = replica(&engine).await;
            test_support::observe_request(&engine, &keeper, request("obs")).await;
            registry.observe(&engine, &away, request("obs-away")).await;
            let shared = registry.get("obs").unwrap();
            if closes_first {
                registry.connection_closed(away.id, away.reattach_token);
            }
            registry.dispose(&shared, observe_codes::MAX_FIRES, "used up");
            if !closes_first {
                registry.connection_closed(away.id, away.reattach_token);
            }
            if late {
                registry.grace_elapsed(away.id);
            }

            let (back, _back_socket) = back(&engine, &away).await;
            registry.observe(&engine, &back, request("obs-away")).await;
            assert!(
                registry.is_empty(),
                "made again (closes first: {closes_first}, late: {late})"
            );
        }
    }

    /// An observer disposed as it passes to another owner, or as one joins
    /// it, leaves nothing in the indexes. Before, it counted against that
    /// one's cap for good.
    #[tokio::test]
    async fn an_observer_disposed_as_it_is_handed_over_is_not_filed() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (_host, _host_socket) = hosted(&engine).await;
        let (from, _from_socket) = replica(&engine).await;
        let (to, _to_socket) = replica(&engine).await;
        let request = test_support::request("obs", "test::hosted", "test::dst", None);
        test_support::observe_request(&engine, &from, request).await;
        let observer = registry.get("obs").unwrap();
        registry.dispose(&observer, observe_codes::EXPIRED, "expired");
        registry.hand_over(&observer, from.id, to.id);
        assert!(registry.by_connection.get(&to.id).is_none());
        registry.co_own(&observer, to.id, "obs-2".to_string(), false);
        assert!(registry.owners.is_empty());
        assert!(registry.aliases.is_empty());
    }
}
