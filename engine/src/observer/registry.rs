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

use dashmap::mapref::entry::Entry;
use iii_filter::Filter;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    ById, Departed, FnKey, Held, ObserverRegistry,
    lifecycle::{
        CaptureSet, Deliver, Flags, NewObserver, ObserveSpec, Observer, Observing, Policy,
        Transition, capture_replacing, translate_legacy,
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
    workers::worker::rbac_session::same_principal,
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
        &observer.id_for_worker(),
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
        // One still buffered when its connection's grace period ended finds
        // the disposal in that connection's expired record.
        if let Some(reason) = self
            .tombstones
            .answer(worker.id, &request.id)
            .or_else(|| self.expired_answer(worker.id, &request.id))
        {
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
        // The worker this one replaces still has its observers: this
        // `observe` takes over the one that is the same, below, or replaces
        // the one that has its id.
        let predecessor = self.successors.get(&worker.id).map(|previous| *previous);
        let replacing = match existing {
            Some(existing) if self.left_behind_by(&existing, worker) => Some(existing),
            Some(existing) if predecessor == Some(existing.observing_connection()) => {
                Some(existing)
            }
            Some(_) => return Err(owned_by_another_connection(&request.id)),
            None => None,
        };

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

        let observing = {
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
        };
        if let Some(predecessor) = predecessor {
            let same = |observer: &Observer| {
                observer.spec_matches(&spec)
                    // What a registration hook may have rewritten.
                    && *observer.function == function
                    && *observer.target == target_key
                    && observer.args == args
                    && observer.filter.to_normalized() == filter.to_normalized()
                    && observer.metadata == activation_metadata
            };
            // An SDK gives each observer a new UUID; an id the worker's author
            // chose says which observer it is.
            let random = |id: &str| Uuid::parse_str(id).is_ok();
            let candidates = match &replacing {
                Some(existing) => vec![existing.clone()],
                None if random(&id) => {
                    let mut held = self.observing_for(predecessor);
                    held.retain(|observer| random(&observer.id));
                    held
                }
                None => Vec::new(),
            };
            let taken = candidates.iter().any(|observer| {
                same(observer) && self.take_over(observer, predecessor, &id, observing.clone())
            });
            if taken {
                self.suspend_if_closing(worker);
                return Ok(());
            }
        }

        let config = self.config();
        let owned = self
            .by_connection
            .get(&worker.id)
            .map(|ids| ids.len())
            .unwrap_or(0);
        if owned >= config.max_per_connection {
            return Err(reject(
                observe_codes::LIMIT_EXCEEDED,
                format!(
                    "this connection already owns {owned} observers (observers.max_per_connection)"
                ),
            ));
        }
        // The observer this one replaces leaves the function as it joins.
        // Under its id and from the worker this one replaces: it leaves as this one is created.
        let succeeded = replacing
            .as_ref()
            .filter(|replaced| Some(replaced.observing_connection()) == predecessor);
        let replaced_here = usize::from(replacing.as_ref().is_some_and(|replaced| {
            *replaced.function == function
                && (succeeded.is_some() || replaced.with_flags(left_behind))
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
            observing,
            flags: Flags {
                observing_connected: true,
                function_available: formats.is_some(),
                target_available,
                owner_acked: self.acked_by_default(&function),
                ack_kept: false,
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

        // Only now that nothing refuses the new one.
        if let Some(replaced) = succeeded {
            self.update(replaced, |flags| flags.observing_connected = false);
        }
        let inserted = self.publish(&observer, worker.id, warnings, replacing.as_ref());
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
        self.suspend_if_closing(worker);
        Ok(())
    }

    /// The connection went away while its `observe` or its `Reattach` was
    /// being handled: its teardown may already have suspended its other
    /// observers, so what it was just given joins them (suspended, grace
    /// timer) instead of staying active with nobody to report to.
    fn suspend_if_closing(self: &Arc<Self>, worker: &WorkerConnection) {
        if worker
            .cleanup_claimed
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.connection_closed(worker.id, worker.reattach_token);
        }
    }

    /// Starts moving what `previous` has to `successor`, the worker that
    /// replaces it, until [`Self::handed_over`]:
    ///
    /// - An `observe` from `successor` with the spec of an observer `previous`
    ///   has takes that observer over instead of creating one. An event finds
    ///   one of the two workers behind the observer, never both and never
    ///   none.
    /// - The observers of a function that `successor` registers again stay
    ///   active while it acks them.
    ///
    /// Until its connection closes, `previous` answers for the calls it was
    /// running, and the observers of its functions get them.
    pub(crate) fn hand_over(&self, previous: Uuid, successor: Uuid) {
        self.successors.insert(successor, previous);
        let served = self.deps.get().map(|deps| {
            let owned = deps.function_owners.iter();
            owned
                .filter(|owner| owner.value().0 == previous)
                .map(|owner| owner.key().clone())
                .collect()
        });
        self.replaced
            .insert(previous, (successor, served.unwrap_or_default()));
    }

    /// Whether `owner` replaced `connection`, itself, through the workers in
    /// between, or as the worker of the same principal that came back under
    /// the name after the last of them disconnected.
    pub(super) fn was_replaced_by(&self, connection: Uuid, owner: Uuid) -> bool {
        let mut current = connection;
        while let Some(next) = self.replaced.get(&current).map(|link| link.0) {
            if next == owner {
                return true;
            }
            current = next;
        }
        if current == connection {
            return false;
        }
        let Some(deps) = self.deps.get() else {
            return false;
        };
        let workers = &deps.workers;
        let (Some(before), Some(now)) =
            (workers.get_worker(&connection), workers.get_worker(&owner))
        else {
            return false;
        };
        let name = workers.get_worker_name(&connection);
        // A name is no proof of who it is: anybody may take a free one.
        !workers.workers.contains_key(&current)
            && name.is_some()
            && name == workers.get_worker_name(&owner)
            && workers.get_namespace(&connection) == workers.get_namespace(&owner)
            && same_principal(before.session.as_deref(), now.session.as_deref())
    }

    /// Whether `caller` hosts `(namespace, function_id)`, which `host` hosts
    /// now, or did until `host` replaced it: the calls it still runs may call it.
    pub(super) fn calls_its_own(
        &self,
        caller: Uuid,
        host: Uuid,
        namespace: &str,
        function_id: &str,
    ) -> bool {
        caller == host
            || (self.served_before(caller, namespace, function_id)
                && self.was_replaced_by(caller, host))
    }

    /// Whether `connection`, replaced since, hosted `(namespace, function_id)`
    /// when it was.
    pub(super) fn served_before(
        &self,
        connection: Uuid,
        namespace: &str,
        function_id: &str,
    ) -> bool {
        self.replaced.get(&connection).is_some_and(|link| {
            link.1
                .contains(&(namespace.to_string(), function_id.to_string()))
        })
    }

    /// `successor` has observed all it was going to: what `previous` still
    /// has leaves with it, as when its connection closes.
    pub(crate) fn handed_over(
        self: &Arc<Self>,
        previous: Uuid,
        reattach_token: Uuid,
        successor: Uuid,
    ) {
        self.successors.remove(&successor);
        self.observing_ended(previous, reattach_token);
        // Closed before the handover began: nothing else would remove it.
        let open = |deps: &super::Deps| deps.workers.workers.contains_key(&previous);
        if !self.deps.get().is_some_and(open) {
            self.replaced.remove(&previous);
        }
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
                Entry::Occupied(held) => {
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
                Entry::Vacant(vacant) => {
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

    /// Whether `worker`, observing under the id of `existing` (another
    /// connection's observer), is that observer's worker back on a new
    /// connection while the observer is suspended: the same worker name in
    /// the same namespace, and `existing`'s observing connection away within
    /// its grace period (decision 51). Such an `observe` replaces `existing`
    /// when its observer is created ([`Self::publish`]). An observer
    /// disposed meanwhile frees the id anyway.
    ///
    /// A worker name is whatever a connection declares, so the two
    /// connections must also be the same principal ([`same_principal`]).
    fn left_behind_by(&self, existing: &Arc<Observer>, worker: &WorkerConnection) -> bool {
        if existing.is_engine_owned() {
            return false;
        }
        let observing = existing.observing();
        let (worker_name, namespace) = self.worker_identity(worker.id);
        if worker_name.is_none()
            || observing.worker_name != worker_name
            || observing.namespace != namespace
            || !same_principal(observing.session.as_deref(), worker.session.as_deref())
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
        let Some(observer) = self.get(id) else {
            tracing::debug!(observer_id = %id, "unobserve for an unknown observer; ignoring");
            // Its handle is disposed: a tombstone of this connection (an
            // observer the engine disposed while the worker was away)
            // answers no later `observe` of the id.
            self.tombstones.remove(connection, id);
            return;
        };
        if observer.observing_connection() != connection {
            tracing::debug!(
                observer_id = %id,
                connection = %connection,
                "unobserve from a connection that does not own the observer; ignoring"
            );
            self.tombstones.remove(connection, id);
            return;
        }
        // A tombstone answers a replay of an observer disposed while its worker
        // was not looking. This worker asked for the disposal and replays no
        // handle it disposed, so the id is free for a new observer of its own
        // at once: a queue subscriber observing again under its stable id
        // finds its backlog.
        self.dispose_unobserved(&observer);
        self.tombstones.remove(connection, id);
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
        // What it had replaced is now replaced by its own successor.
        let relinking = self
            .relinking
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, (successor, _))) = self.replaced.remove(&connection) {
            #[cfg(test)]
            super::interleave::point();
            for mut link in self.replaced.iter_mut() {
                if link.0 == connection {
                    link.0 = successor;
                }
            }
        }
        drop(relinking);
        self.observing_ended(connection, reattach_token);
    }

    /// [`Self::connection_closed`] for what `connection` observed. A replaced
    /// worker observes nothing more and still answers for its functions.
    fn observing_ended(self: &Arc<Self>, connection: Uuid, reattach_token: Uuid) {
        // Nothing more is queued for this connection.
        self.notifiers.remove(&connection);
        let mut observers: Vec<Arc<Observer>> = self
            .observing_for(connection)
            .into_iter()
            .filter(|o| o.observing_connection() == connection)
            .collect();
        if !observers.is_empty() {
            self.suspend_for_close(connection, &mut observers);
        }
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
        if !self.start_grace(connection, reattach_token, deadline, !observers.is_empty()) {
            return;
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

    /// Files `connection`'s grace period with every disposal its replays may
    /// ask for, if it has any or `holds_observers`. Returns whether it did.
    ///
    /// All under the record's lock, so that no disposal is marked saved before
    /// a record has it. A `Reattach` that claimed the earlier record takes the
    /// tombstones, then reads this one.
    fn start_grace(
        &self,
        connection: Uuid,
        token: Uuid,
        deadline: tokio::time::Instant,
        holds_observers: bool,
    ) -> bool {
        let entry = self.departed.entry(connection);
        let mut disposed = self.tombstones_in_effect(connection);
        #[cfg(test)]
        super::interleave::point();
        if disposed.is_empty() && !holds_observers {
            return false;
        }
        // An `observe` handled after an earlier grace period ended closes the
        // connection again: what that period recorded waits with the rest. It
        // stays in the expired record too, until a `Reattach` succeeds, for
        // one that looked for this record just before it was filed. A record
        // still waiting took it when it was filed.
        if matches!(entry, Entry::Vacant(_))
            && let Some(expired) = self.expired.get(&connection)
            && expired.until > Instant::now()
        {
            disposed.extend(expired.disposed.iter().cloned());
        }
        #[cfg(test)]
        super::interleave::point();
        let mut departed = Departed {
            token,
            deadline,
            timer: None,
            disposed,
        };
        match entry {
            // A second close keeps what the first one kept.
            Entry::Occupied(mut entry) => {
                let previous = entry.get_mut();
                departed.disposed.append(&mut previous.disposed);
                if let Some(timer) = previous.timer.take() {
                    timer.abort();
                }
                *previous = departed;
            }
            Entry::Vacant(entry) => {
                entry.insert(departed);
            }
        }
        true
    }

    /// Suspends the `observers` of `connection`, which is gone, and leaves
    /// those another connection has by now out of them.
    fn suspend_for_close(self: &Arc<Self>, connection: Uuid, observers: &mut Vec<Arc<Observer>>) {
        // Suspended one by one, and taken out of their functions' active
        // sets together: one change of each function's set. The connection
        // that would hear about it is gone.
        let mut left = Vec::with_capacity(observers.len());
        let mut gone = Vec::new();
        for observer in observers.iter() {
            if let Some(transition) = self.suspend(observer, connection) {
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
        // Not those a `Reattach` or the worker's replacement took meanwhile.
        observers.retain(|observer| observer.observing_connection() == connection);
        // Their functions' owners let them go until the worker reattaches.
        self.withdraw_all_while_away(observers);
        // A returning observer may have held later returning observers of
        // the same function behind it. Once it leaves again, they can proceed.
        self.announce_returned(observers);
    }

    /// Why `id` is gone, if `connection`'s grace period ended with it disposed.
    fn expired_answer(&self, connection: Uuid, id: &str) -> Option<ErrorBody> {
        let expired = self.expired.get(&connection)?;
        if expired.until <= Instant::now() {
            return None;
        }
        let (_, reason) = expired.disposed.iter().find(|(gone, _)| &**gone == id)?;
        Some((**reason).clone())
    }

    /// A disposal may have been lost on disconnect. Keep its reason for
    /// replay unless the worker already created another observer under the id.
    fn tombstones_in_effect(&self, connection: Uuid) -> Vec<(Arc<str>, Arc<ErrorBody>)> {
        self.tombstones
            .save_at_close(connection)
            .into_iter()
            .filter_map(|(id, reason)| {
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
        if self.grace_ends_at(connection, deadline) {
            self.end_grace(connection, deadline);
        }
    }

    /// Whether `connection`'s grace period is still the one ending at
    /// `deadline`: no `Reattach` claimed its record and no close replaced it.
    fn grace_ends_at(&self, connection: Uuid, deadline: tokio::time::Instant) -> bool {
        self.departed
            .get(&connection)
            .is_some_and(|departed| departed.deadline == deadline)
    }

    /// Ends `connection`'s grace period now, whatever its deadline.
    #[cfg(test)]
    fn grace_elapsed(&self, connection: Uuid) {
        let deadline = self
            .departed
            .get(&connection)
            .map(|departed| departed.deadline);
        if let Some(deadline) = deadline {
            self.end_grace(connection, deadline);
        }
    }

    /// The record stays until its disposals are in the expired one, so that a
    /// `Reattach` or another close meanwhile finds them in one of the two.
    /// Whichever comes first owns the observers left.
    fn end_grace(&self, connection: Uuid, deadline: tokio::time::Instant) {
        for observer in self.observing_for(connection) {
            #[cfg(test)]
            super::interleave::point();
            let due = self.dispose_suspended(
                &observer,
                connection,
                deadline,
                observe_codes::OBSERVER_DISCONNECTED,
                "the observing worker did not reattach within observers.observer_grace_ms",
            );
            if !due {
                return;
            }
        }
        #[cfg(test)]
        super::interleave::point();
        let Entry::Occupied(mut entry) = self.departed.entry(connection) else {
            return;
        };
        if entry.get().deadline != deadline {
            return;
        }
        // Keep both the answers saved at close and disposals during grace.
        let token = entry.get().token;
        let mut disposed = std::mem::take(&mut entry.get_mut().disposed);
        disposed.extend(
            self.tombstones
                .take(connection)
                .into_iter()
                .map(|(id, record)| (id, record.reason)),
        );
        self.remember_expired(connection, token, disposed);
        // Last: removing the entry lets go of its lock.
        entry.remove();
    }

    /// `Reattach` from `connection`, presenting `token` for `previous`:
    /// re-parents `previous`'s suspended observers, counters intact. Returns
    /// whether it did. Works whether `previous` is still being torn down or
    /// is long gone, as long as its grace period has not ended. After that,
    /// see [`Self::reattach_late`].
    ///
    /// `max_per_connection` is not applied again: these were created already.
    /// The engine rechecks RBAC against the new session. It disposes an
    /// observer with `FORBIDDEN` if the session excludes its worker name,
    /// cannot invoke its function or target, or its
    /// `rbac.on_observer_registration_function_id` hook denies the observer.
    /// The hook receives the new session's context as at creation. An object
    /// answer keeps the observer as it is: a rewrite applies to a new
    /// registration.
    ///
    /// The new connection may close meanwhile, and another one reattach in
    /// its place. An observer not yet admitted by then stays suspended, for
    /// that one or until the grace period ends.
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
            self.suspend_if_closing(new_connection);
            return false;
        };
        if let Some(timer) = &departed.timer {
            timer.abort();
        }
        #[cfg(test)]
        super::interleave::point();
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
        for Held(observer) in held {
            let mut observing = observer.observing();
            if observing.connection != previous {
                continue;
            }
            // What this session may not have is disposed in the same step that
            // moves it, without the refused name: no listing, and no later
            // `Reattach`, finds it here before the refusal. The connection
            // still receives the disposal and owns its replay, even if expiry
            // has already started. Once the connection began to close, it
            // refuses nothing: the next `Reattach` checks its own session.
            let refusal = new_connection
                .session
                .as_ref()
                .filter(|_| !new_connection.cleanup_claimed.load(Ordering::SeqCst))
                .and_then(|session| {
                    if let Some(name) = observing
                        .worker_name
                        .take_if(|name| !session.may_hold_worker_name(name))
                    {
                        return Some(format!(
                            "worker name '{name}' not allowed for the reconnected worker"
                        ));
                    }
                    let (namespace, function) = [&*observer.function, &*observer.target]
                        .into_iter()
                        .find(|(namespace, function)| {
                            !engine.is_function_allowed(session, Some(namespace), function)
                        })?;
                    Some(format!(
                        "function '{function}' not allowed in namespace '{namespace}' \
                         for the reconnected worker"
                    ))
                });
            let observing = Observing {
                connection,
                worker_name: observing.worker_name,
                namespace: observing.namespace,
                session: new_connection.session.clone(),
                answered: false,
            };
            if let Some(refusal) = refusal {
                self.dispose_moving(&observer, observing, observe_codes::FORBIDDEN, refusal);
                continue;
            }
            observer.set_observing(observing);
            self.by_connection
                .entry(connection)
                .or_default()
                .insert(Held(observer.clone()));
            #[cfg(test)]
            super::interleave::point();
            // Disposed meanwhile: its index entries are gone, and so must the
            // one just added, or it would count against the cap forever.
            let live = self
                .by_id
                .get(&observer.id)
                .is_some_and(|current| Arc::ptr_eq(&current.key().0, &observer));
            if !live {
                let gone = Held(observer.clone());
                self.by_connection
                    .remove_if_mut(&connection, |_, observing| {
                        observing.remove(&gone);
                        observing.is_empty()
                    });
                continue;
            }
            admitted.push(observer);
        }
        // Disposals while away keep their original deadlines. Those saved
        // at close get a new grace period in which to answer the replay.
        for (id, record) in self.tombstones.take(previous) {
            self.tombstones
                .remember(connection, id, record.reason, record.until, false);
        }
        self.restore_disposals(connection, departed.disposed);
        #[cfg(test)]
        super::interleave::point();
        // Another close since the claim may have saved some of them in a
        // record of its own before they were taken. That record stays: its
        // grace period ends the observers it was filed for.
        let since = self
            .departed
            .get(&previous)
            .map(|later| later.disposed.clone());
        self.restore_disposals(connection, since.unwrap_or_default());
        // If that grace period has ended too, they are in the expired record,
        // filed before the other one went. What an earlier grace period
        // recorded is in the claimed record as well.
        if let Some((_, expired)) = self.expired.remove(&previous)
            && expired.until > Instant::now()
        {
            self.restore_disposals(connection, expired.disposed);
        }
        let hook = new_connection.session.as_ref().and_then(|session| {
            let hook = session
                .config
                .rbac
                .as_ref()?
                .on_observer_registration_function_id
                .as_ref()?;
            Some((hook, &session.context))
        });
        let mut moved = Vec::with_capacity(admitted.len());
        for observer in admitted {
            let mut denied = None;
            if let Some((hook, context)) = hook {
                // The next `Reattach` asks for its own session.
                if new_connection.cleanup_claimed.load(Ordering::SeqCst) {
                    break;
                }
                let input = requested_registration_hook_input(&observer, context);
                if registration_hook(engine, hook, connection, &observer.id, input)
                    .await
                    .is_none()
                {
                    denied = Some(Arc::new(ErrorBody::new(
                        observe_codes::FORBIDDEN,
                        "observer registration denied by the registration hook for the \
                         reconnected worker",
                    )));
                }
            }
            // The teardown claims the connection before it suspends its
            // observers under the lock this reads the claim in: either it is
            // seen here, or it suspends this observer afterwards. Once it
            // began, the hook's answer counts for nothing.
            let mut resumed = false;
            self.update_held_by(&observer, connection, |flags| {
                if new_connection.cleanup_claimed.load(Ordering::SeqCst) {
                    return;
                }
                if denied.is_some() {
                    if flags.disposed.is_none() {
                        flags.disposed = denied;
                    }
                    return;
                }
                flags.observing_connected = true;
                flags.returning = true;
                resumed = true;
            });
            if resumed {
                moved.push(observer);
            }
        }
        // Each function's owner let them go when the worker left; it hears
        // about them again, in creation order, and they go active on its ack.
        self.announce_returned(&moved);
        self.suspend_if_closing(new_connection);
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
        self.restore_disposals(connection, expired.disposed);
        tracing::info!(
            previous = %previous,
            connection = %connection,
            observers = count,
            "Reattach after the grace period: the observers stay disposed"
        );
    }

    fn restore_disposals(&self, connection: Uuid, disposed: Vec<(Arc<str>, Arc<ErrorBody>)>) {
        let until = Instant::now() + Duration::from_millis(self.config().observer_grace_ms);
        for (id, reason) in disposed {
            self.tombstones
                .remember(connection, id, reason, until, false);
        }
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
    use tokio::sync::{Notify, mpsc};

    use super::super::{ObserverRegistry, ObserversConfig, events::test_support};
    use crate::{
        engine::{Engine, EngineTrait, Handler, Outbound, RegisterFunctionRequest},
        function::FunctionResult,
        protocol::{ObserverState, observe_codes},
        worker_connections::WorkerConnection,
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
        assert!(registry.tombstones.get(worker.id, "refused").is_none());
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

    /// A restart can reuse an id while the previous worker is still away.
    /// Neither disposal may replace the other, including on a late return.
    async fn replay_replaced_and_expired(late: bool) {
        use crate::protocol::Message;

        let engine = engine_with_functions();
        let registry = &engine.observers;
        let (original, _original_socket) = test_support::worker(&engine);
        let (restart, _restart_socket) = test_support::worker(&engine);
        let name = |id: &uuid::Uuid| {
            engine.worker_registry.update_worker_metadata(
                id,
                "node".to_string(),
                None,
                Some("watcher".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            );
        };
        name(&original.id);
        let mut request = test_support::request("shared", "test::src", "test::dst", None);
        request.max_fires = Some(3);
        test_support::observe_request(&engine, &original, request.clone()).await;
        registry.connection_closed(original.id, original.reattach_token);
        name(&restart.id);
        test_support::observe_request(&engine, &restart, request.clone()).await;
        let replacement = registry.get("shared").unwrap();
        assert_eq!(replacement.observing_connection(), restart.id);
        if late {
            registry.grace_elapsed(original.id);
        }

        registry.connection_closed(restart.id, restart.reattach_token);
        registry.dispose(&replacement, observe_codes::EXPIRED, "expired");
        for (previous, expected, within_grace) in [
            (&original, observe_codes::OBSERVER_DISCONNECTED, !late),
            (&restart, observe_codes::EXPIRED, true),
        ] {
            let (back, mut socket) = test_support::worker(&engine);
            let token = previous.reattach_token.to_string();
            assert_eq!(
                registry
                    .reattach(&engine, previous.id, Some(&token), &back)
                    .await,
                within_grace
            );
            registry.observe(&engine, &back, request.clone()).await;
            match received(&mut socket).as_slice() {
                [
                    Message::ObserveResult {
                        state: ObserverState::Disposed,
                        error: Some(reason),
                        ..
                    },
                ] => assert_eq!(reason.code, expected),
                other => panic!("expected disposal with {expected}, got {other:?}"),
            }
            assert!(
                registry.get("shared").is_none(),
                "replay created an observer"
            );
        }
    }

    #[tokio::test]
    async fn replacement_expiry_preserves_the_earlier_workers_disposal() {
        replay_replaced_and_expired(false).await;
    }

    #[tokio::test]
    async fn late_reattach_preserves_the_replacements_expiry() {
        replay_replaced_and_expired(true).await;
    }

    /// A succession of connections reusing another id must not consume
    /// the slot for a disconnected worker's only disposal answer.
    #[tokio::test]
    async fn repeated_ids_do_not_evict_an_unrelated_expiry_during_grace() {
        use std::time::Duration;

        use super::super::tombstones::MAX_TOMBSTONES;
        use crate::protocol::{ErrorBody, Message};

        let engine = engine_with_functions();
        let registry = &engine.observers;
        let (first, _socket) = test_support::worker(&engine);
        let mut request = test_support::request("limited", "test::src", "test::dst", None);
        request.max_fires = Some(1);
        test_support::observe_request(&engine, &first, request.clone()).await;
        registry.connection_closed(first.id, first.reattach_token);
        registry.dispose(
            &registry.get("limited").unwrap(),
            observe_codes::EXPIRED,
            "expired",
        );

        let until = registry.tombstones.get(first.id, "limited").unwrap().until;
        let reason = Arc::new(ErrorBody::new(observe_codes::MAX_FIRES, "done"));
        for _ in 0..MAX_TOMBSTONES {
            registry.tombstones.remember(
                uuid::Uuid::new_v4(),
                Arc::from("reused"),
                reason.clone(),
                until + Duration::from_secs(1),
                false,
            );
        }

        let (back, mut socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, first.id, Some(&token), &back)
                .await
        );
        registry.observe(&engine, &back, request).await;
        match received(&mut socket).as_slice() {
            [
                Message::ObserveResult {
                    state: ObserverState::Disposed,
                    error: Some(reason),
                    ..
                },
            ] => assert_eq!(reason.code, observe_codes::EXPIRED),
            other => panic!("expected the original expiry, got {other:?}"),
        }
        assert!(registry.get("limited").is_none());
    }

    /// A listing can take a reference before reattach and read its worker
    /// after disposal. Only the disposal should reach the new connection.
    #[tokio::test]
    async fn a_refused_name_never_moves_to_the_reconnecting_worker() {
        use crate::{protocol::Message, workers::worker::rbac_session::handle_session};

        let engine = engine_with_functions();
        let registry = &engine.observers;
        let (first, _socket) = test_support::worker(&engine);
        engine.worker_registry.update_worker_metadata(
            &first.id,
            "node".to_string(),
            None,
            Some("billing".to_string()),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let request = test_support::request("watch", "test::src", "test::dst", None);
        let expiring = test_support::request("expiring", "test::src", "test::dst", None);
        for observer in [&request, &expiring] {
            test_support::observe_request(&engine, &first, observer.clone()).await;
        }
        registry.connection_closed(first.id, first.reattach_token);
        let listed = registry.get("watch").unwrap();
        assert_eq!(listed.state(), ObserverState::Suspended);
        assert_eq!(listed.observing().worker_name.as_deref(), Some("billing"));

        // Stop expiry between the state transition and the index cleanup.
        // Reattach must preserve this earlier reason for the replay.
        let expired = registry.get("expiring").unwrap();
        let expiry = registry
            .transition(&expired, |flags| {
                flags.disposed = Some(Arc::new(super::reject(observe_codes::EXPIRED, "expired")));
            })
            .unwrap();

        let (mut second, mut socket) = test_support::worker(&engine);
        let mut session = handle_session(
            "127.0.0.1:0".parse().unwrap(),
            engine.clone(),
            Arc::default(),
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
        session.worker_names = Some(vec!["ops".to_string()]);
        second.session = Some(Arc::new(session));
        let token = first.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, first.id, Some(&token), &second)
                .await
        );

        let identity = listed.observing();
        assert_eq!(identity.connection, second.id);
        assert!(identity.worker_name.is_none());
        registry.settle(&expired, expiry);
        assert!(expired.observing().worker_name.is_none());
        assert!(registry.get("watch").is_none());
        assert!(registry.observing_for(second.id).is_empty());
        registry.observe(&engine, &second, request).await;
        registry.observe(&engine, &second, expiring).await;
        match received(&mut socket).as_slice() {
            [
                Message::ObserverStateChanged {
                    state: ObserverState::Disposed,
                    reason: Some(reason),
                    ..
                },
                Message::ObserveResult {
                    state: ObserverState::Disposed,
                    error: Some(error),
                    ..
                },
                Message::ObserveResult {
                    state: ObserverState::Disposed,
                    error: Some(expiry),
                    ..
                },
            ] => {
                assert_eq!(reason.code, observe_codes::FORBIDDEN);
                assert_eq!(error.code, reason.code);
                assert_eq!(expiry.code, observe_codes::EXPIRED);
            }
            other => panic!("expected the disposal and both replays, got {other:?}"),
        }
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
        assert!(registry.tombstones.get(second.id, "obs").is_none());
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
            assert!(registry.tombstones.get(first.id, "obs").unwrap().heard);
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
        assert!(registry.tombstones.get(second.id, "obs").unwrap().heard);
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
            registry.tombstones.get(third.id, "obs").is_some()
                && registry.tombstones.get(second.id, "obs").is_none()
                && registry.tombstones.get(first.id, "obs").is_none(),
            "only the live connection given a tombstone is marked"
        );
    }

    /// The end of the grace period does not cut an answer short: an `observe`
    /// of the old connection handled only then is answered with the disposal
    /// instead of creating the observer again, and a late `Reattach` still
    /// finds the disposal too.
    #[tokio::test]
    async fn the_end_of_the_grace_period_keeps_answering_the_old_connection() {
        use crate::protocol::Message;

        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (first, mut first_socket) = test_support::worker(&engine);
        let request = test_support::request("obs", "test::src", "test::dst", None);
        test_support::observe_request(&engine, &first, request.clone()).await;
        registry.connection_closed(first.id, first.reattach_token);
        registry.grace_elapsed(first.id);
        assert!(registry.get("obs").is_none());

        let (second, mut second_socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        for (worker, socket) in [(&first, &mut first_socket), (&second, &mut second_socket)] {
            // Refused after the grace period, but it brings the disposals.
            if worker.id == second.id {
                assert!(
                    !registry
                        .reattach(&engine, first.id, Some(&token), worker)
                        .await
                );
            }
            received(socket);
            registry.observe(&engine, worker, request.clone()).await;
            match received(socket).as_slice() {
                [
                    Message::ObserveResult {
                        state: ObserverState::Disposed,
                        error: Some(error),
                        ..
                    },
                ] => assert_eq!(error.code, observe_codes::OBSERVER_DISCONNECTED),
                other => panic!("the disposal answers the replay, got {other:?}"),
            }
            assert!(registry.get("obs").is_none(), "the replay created nothing");
        }
    }

    /// An `observe` that finishes after its connection's grace period ended
    /// closes the connection again. What the first period recorded is still
    /// answered after a `Reattach`, within the second period or after it.
    #[tokio::test]
    async fn a_second_close_keeps_what_an_ended_grace_period_recorded() {
        use crate::protocol::Message;

        for late in [false, true] {
            let engine = engine_with_functions();
            let registry = engine.observers.clone();
            let (first, _first_socket) = test_support::worker(&engine);
            let request = test_support::request("obs", "test::src", "test::dst", None);
            test_support::observe_request(&engine, &first, request.clone()).await;
            registry.connection_closed(first.id, first.reattach_token);
            registry.grace_elapsed(first.id);

            let slow = test_support::request("slow", "test::src", "test::dst", None);
            test_support::observe_request(&engine, &first, slow).await;
            registry.connection_closed(first.id, first.reattach_token);
            if late {
                registry.grace_elapsed(first.id);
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
            assert!(
                matches!(
                    received(&mut socket).as_slice(),
                    [Message::ObserveResult {
                        state: ObserverState::Disposed,
                        ..
                    }]
                ),
                "late {late}: the disposal answers the replay"
            );
            assert!(registry.get("obs").is_none(), "the replay created nothing");
        }
    }

    /// Where a disposal is when a second close of its connection races a
    /// `Reattach` or the end of the first close's grace period, or when those
    /// two race each other.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum DisposalIn {
        Tombstone,
        FirstRecord,
        ExpiredRecord,
        EndingGrace,
        EndingGraceUnclosed,
        SecondGrace,
    }

    /// Closes a connection a second time, as an `observe` handled late does,
    /// while another thread reattaches it or ends its first grace period; or
    /// ends that period, or the second close's, while another thread
    /// reattaches the connection. The next connection must hear the disposal,
    /// and an observer it took over must not stay suspended. Threads pause at
    /// random where one hands the disposals to the other.
    fn race_a_second_close(disposal: DisposalIn) {
        use std::sync::Barrier;

        use super::super::interleave;
        use crate::protocol::Message;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        for round in 1..=500u64 {
            let seed = round.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let (first, _first_socket) = test_support::worker(&engine);
            let id = format!("obs-{round}");
            let request = test_support::request(&id, "test::src", "test::dst", None);
            runtime.block_on(test_support::observe_request(
                &engine,
                &first,
                request.clone(),
            ));
            let dispose = || {
                registry.dispose(
                    &registry.get(&id).unwrap(),
                    observe_codes::MAX_FIRES,
                    "the observer fired 1 times, its max_fires",
                );
            };
            if matches!(disposal, DisposalIn::Tombstone | DisposalIn::SecondGrace) {
                registry.connection_closed(first.id, first.reattach_token);
                dispose();
            } else {
                dispose();
                registry.connection_closed(first.id, first.reattach_token);
            }
            if disposal == DisposalIn::ExpiredRecord {
                registry.grace_elapsed(first.id);
            }
            let slow = format!("slow-{round}");
            runtime.block_on(test_support::observe_request(
                &engine,
                &first,
                test_support::request(&slow, "test::src", "test::dst", None),
            ));

            let (second, mut socket) = test_support::worker(&engine);
            let token = first.reattach_token.to_string();
            let reattach =
                || runtime.block_on(registry.reattach(&engine, first.id, Some(&token), &second));
            let barrier = Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let _entered = runtime.enter();
                    interleave::enable(seed);
                    barrier.wait();
                    if disposal == DisposalIn::EndingGraceUnclosed {
                        registry.grace_elapsed(first.id);
                    } else {
                        registry.connection_closed(first.id, first.reattach_token);
                    }
                    if disposal == DisposalIn::SecondGrace {
                        registry.grace_elapsed(first.id);
                    }
                });
                scope.spawn(|| {
                    let _entered = runtime.enter();
                    interleave::enable(seed.rotate_left(32));
                    barrier.wait();
                    for _ in 0..seed >> 52 {
                        std::hint::spin_loop();
                    }
                    if disposal == DisposalIn::EndingGrace {
                        registry.grace_elapsed(first.id);
                    } else {
                        reattach();
                    }
                });
            });
            if disposal == DisposalIn::EndingGrace {
                reattach();
            }

            received(&mut socket);
            runtime.block_on(registry.observe(&engine, &second, request));
            let answers = received(&mut socket);
            let answered = answers.iter().any(|answer| {
                matches!(
                    answer,
                    Message::ObserveResult { id: of, state: ObserverState::Disposed, .. } if *of == id
                )
            });
            assert!(answered, "{disposal:?}, {id}: disposal lost: {answers:?}");
            assert!(registry.get(&id).is_none(), "{id}: created again");
            if let Some(slow) = registry.get(&slow) {
                assert!(
                    slow.observing_connection() != second.id
                        || slow.state() != ObserverState::Suspended,
                    "{disposal:?}, {id}: suspended on a live connection"
                );
                registry.dispose(&slow, observe_codes::EXPIRED, "the round ended");
            }
        }
    }

    #[test]
    fn a_second_close_racing_a_reattach_keeps_a_disposal_in_a_tombstone() {
        race_a_second_close(DisposalIn::Tombstone);
    }

    #[test]
    fn a_second_close_racing_a_reattach_keeps_the_first_closes_record() {
        race_a_second_close(DisposalIn::FirstRecord);
    }

    #[test]
    fn a_second_close_racing_a_reattach_keeps_the_expired_record() {
        race_a_second_close(DisposalIn::ExpiredRecord);
    }

    #[test]
    fn a_second_close_racing_the_end_of_the_grace_period_keeps_its_disposals() {
        race_a_second_close(DisposalIn::EndingGrace);
    }

    #[test]
    fn a_reattach_racing_the_end_of_the_grace_period_keeps_its_disposals() {
        race_a_second_close(DisposalIn::EndingGraceUnclosed);
    }

    #[test]
    fn a_reattach_racing_the_end_of_a_second_grace_period_keeps_its_disposals() {
        race_a_second_close(DisposalIn::SecondGrace);
    }

    /// A connection whose session asks `hook` about every observer it takes.
    fn worker_asking(engine: &Engine, hook: &str) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
        worker_in_session(engine, Some(hook), None)
    }

    /// A connection whose session asks `hook`, if any, about every observer
    /// it takes, and may hold only the worker name `name`, if given.
    fn worker_in_session(
        engine: &Engine,
        hook: Option<&str>,
        name: Option<&str>,
    ) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
        use crate::workers::worker::{
            WorkerManagerConfig,
            rbac_config::{FunctionFilter, RbacConfig},
            rbac_session::Session,
        };
        let (tx, socket) = mpsc::channel(1024);
        let worker = WorkerConnection::with_session(
            tx,
            Session {
                engine: Arc::new(Engine::new()),
                config: Arc::new(WorkerManagerConfig {
                    rbac: Some(RbacConfig {
                        auth_function_id: None,
                        expose_functions: vec![FunctionFilter::match_pattern("*")],
                        on_function_registration_function_id: None,
                        on_observer_registration_function_id: hook.map(str::to_string),
                    }),
                    ..WorkerManagerConfig::default()
                }),
                ip_address: "127.0.0.1".to_string(),
                session_id: uuid::Uuid::new_v4(),
                namespaces: Default::default(),
                allowed_functions: vec![],
                forbidden_functions: vec![],
                allow_function_registration: true,
                context: Value::Null,
                function_registration_prefix: None,
                worker_names: name.map(|name| vec![name.to_string()]),
            },
        );
        engine.worker_registry.register_worker(worker.clone());
        (worker, socket)
    }

    /// A registration hook that says when it was asked and answers when told.
    struct HeldHook {
        asked: Arc<Notify>,
        answer: Arc<Notify>,
    }

    fn held_hook(engine: &Engine, id: &str, answer: Value) -> HeldHook {
        let hook = HeldHook {
            asked: Arc::default(),
            answer: Arc::default(),
        };
        let (asked, told) = (hook.asked.clone(), hook.answer.clone());
        engine.register_function_handler(
            RegisterFunctionRequest {
                function_id: id.to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
            Handler::new(move |_input: Value| {
                let (asked, told, answer) = (asked.clone(), told.clone(), answer.clone());
                async move {
                    asked.notify_one();
                    told.notified().await;
                    FunctionResult::Success(Some(answer))
                }
            }),
        );
        hook
    }

    /// Tears `worker`'s connection down as the engine does.
    fn close(registry: &Arc<ObserverRegistry>, worker: &WorkerConnection) {
        worker.cleanup_claimed.store(true, Ordering::SeqCst);
        registry.connection_closed(worker.id, worker.reattach_token);
    }

    /// `Reattach` from `worker` for `previous`, on a task of its own.
    fn reattaching(
        engine: &Arc<Engine>,
        previous: &WorkerConnection,
        worker: &WorkerConnection,
    ) -> tokio::task::JoinHandle<bool> {
        let (engine, worker) = (engine.clone(), worker.clone());
        let (previous, token) = (previous.id, previous.reattach_token.to_string());
        tokio::spawn(async move {
            let registry = engine.observers.clone();
            registry
                .reattach(&engine, previous, Some(&token), &worker)
                .await
        })
    }

    /// An engine with the observer `obs`, whose connection has closed.
    async fn left_by_its_worker() -> (Arc<Engine>, WorkerConnection) {
        let engine = engine_with_functions();
        let (first, _socket) = test_support::worker(&engine);
        let request = test_support::request("obs", "test::src", "test::dst", None);
        test_support::observe_request(&engine, &first, request).await;
        close(&engine.observers, &first);
        (engine, first)
    }

    /// A reattaching connection closes while its registration hook answers.
    /// The answer, given for a connection that is gone, neither makes the
    /// observer active nor disposes it: it waits for the next `Reattach`, or
    /// its grace period ends.
    #[tokio::test]
    async fn a_connection_closing_during_its_reattach_leaves_its_observers_suspended() {
        for (answer, back) in [
            (serde_json::json!({}), true),
            (serde_json::json!({}), false),
            (Value::Bool(false), true),
            (Value::Bool(false), false),
        ] {
            let (engine, first) = left_by_its_worker().await;
            let registry = &engine.observers;
            let hook = held_hook(&engine, "test::hook", answer.clone());
            let (second, _second_socket) = worker_asking(&engine, "test::hook");
            let reattach = reattaching(&engine, &first, &second);
            hook.asked.notified().await;
            close(registry, &second);
            hook.answer.notify_one();
            reattach.await.unwrap();
            assert_eq!(
                state(&engine, "obs"),
                Some(ObserverState::Suspended),
                "answered {answer}"
            );

            if back {
                let (third, _third_socket) = test_support::worker(&engine);
                assert!(reattaching(&engine, &second, &third).await.unwrap());
                assert_eq!(state(&engine, "obs"), Some(ObserverState::Active));
            } else {
                registry.grace_elapsed(second.id);
                assert!(registry.get("obs").is_none(), "its grace period ended");
            }
        }
    }

    /// A reattaching connection closes before its `Reattach` took anything:
    /// its close found no observers. They still wait under its token.
    #[tokio::test]
    async fn a_reattach_on_a_connection_that_closed_first_loses_no_observer() {
        for back in [true, false] {
            let (engine, first) = left_by_its_worker().await;
            let registry = &engine.observers;
            let (second, _second_socket) = test_support::worker(&engine);
            close(registry, &second);
            reattaching(&engine, &first, &second).await.unwrap();
            assert_eq!(state(&engine, "obs"), Some(ObserverState::Suspended));

            if back {
                let (third, _third_socket) = test_support::worker(&engine);
                assert!(reattaching(&engine, &second, &third).await.unwrap());
                assert_eq!(state(&engine, "obs"), Some(ObserverState::Active));
            } else {
                registry.grace_elapsed(second.id);
                assert!(registry.get("obs").is_none(), "its grace period ended");
            }
        }
    }

    /// As above, after the grace period: the next connection's replay still
    /// hears of the disposal.
    #[tokio::test]
    async fn a_late_reattach_on_a_connection_that_closed_first_loses_no_disposal() {
        let (engine, first) = left_by_its_worker().await;
        let registry = &engine.observers;
        registry.grace_elapsed(first.id);
        let (second, _second_socket) = test_support::worker(&engine);
        close(registry, &second);
        assert!(!reattaching(&engine, &first, &second).await.unwrap());

        let (third, _third_socket) = test_support::worker(&engine);
        reattaching(&engine, &second, &third).await.unwrap();
        let request = test_support::request("obs", "test::src", "test::dst", None);
        registry.observe(&engine, &third, request).await;
        assert!(registry.get("obs").is_none(), "the replay created it again");
    }

    /// A reattaching connection closes while its registration hook answers,
    /// and the next one takes the observer. The late answer, given for the
    /// closed connection's session, neither disposes the observer nor makes
    /// it active before the next connection's own hook allowed it.
    #[tokio::test]
    async fn a_late_hook_answer_leaves_the_next_connections_observer_alone() {
        for answer in [serde_json::json!({}), Value::Bool(false)] {
            let (engine, first) = left_by_its_worker().await;
            let registry = &engine.observers;
            let late = held_hook(&engine, "test::late", answer.clone());
            let own = held_hook(&engine, "test::own", serde_json::json!({}));
            let (second, _second_socket) = worker_asking(&engine, "test::late");
            let (third, _third_socket) = worker_asking(&engine, "test::own");
            let stale = reattaching(&engine, &first, &second);
            late.asked.notified().await;
            close(registry, &second);
            let current = reattaching(&engine, &second, &third);
            own.asked.notified().await;

            late.answer.notify_one();
            stale.await.unwrap();
            assert_eq!(
                state(&engine, "obs"),
                Some(ObserverState::Suspended),
                "answered {answer}"
            );
            own.answer.notify_one();
            assert!(current.await.unwrap());
            assert_eq!(state(&engine, "obs"), Some(ObserverState::Active));
            assert_eq!(
                registry.get("obs").unwrap().observing_connection(),
                third.id
            );
        }
    }

    /// A connection's close racing its own `Reattach`: the observer ends up
    /// suspended and the next connection gets it back. Threads pause at
    /// random inside both.
    #[test]
    fn a_close_racing_its_connections_reattach_leaves_its_observers_suspended() {
        use std::sync::Barrier;

        use super::super::interleave;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (engine, mut previous) = runtime.block_on(left_by_its_worker());
        let registry = engine.observers.clone();
        for round in 0..500u64 {
            let seed = (round + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let (closing, _closing_socket) = test_support::worker(&engine);
            let reattach = |from: &WorkerConnection, to: &WorkerConnection| {
                let token = from.reattach_token.to_string();
                runtime.block_on(registry.reattach(&engine, from.id, Some(&token), to))
            };
            let barrier = Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let _entered = runtime.enter();
                    interleave::enable(seed);
                    barrier.wait();
                    for _ in 0..seed >> 52 {
                        std::hint::spin_loop();
                    }
                    close(&registry, &closing);
                });
                scope.spawn(|| {
                    interleave::enable(seed.rotate_left(32));
                    barrier.wait();
                    reattach(&previous, &closing);
                });
            });
            assert_eq!(
                state(&engine, "obs"),
                Some(ObserverState::Suspended),
                "round {round}: active for a closed connection"
            );
            let (back, _back_socket) = test_support::worker(&engine);
            assert!(reattach(&closing, &back), "round {round}: nothing filed");
            assert_eq!(state(&engine, "obs"), Some(ObserverState::Active));
            close(&registry, &back);
            previous = back;
        }
    }

    /// A reattaching connection whose session refuses the observer's worker
    /// name closes, and the next one reattaches in its place. A session that
    /// may not hold the name never resumes the observer, and one that may
    /// keeps what it resumed: the refusal does not reach it there. The first
    /// one's thread pauses at random; the other starts after a varying delay.
    #[test]
    fn a_refused_name_holds_for_the_next_connection_and_only_there() {
        use std::sync::Barrier;

        use super::super::interleave;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        for round in 0..1000u64 {
            let seed = (round + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let may_hold = round % 2 == 0;
            let id = format!("obs-{round}");
            let (first, _first_socket) = test_support::worker(&engine);
            engine.worker_registry.update_worker_metadata(
                &first.id,
                "node".to_string(),
                None,
                Some("billing".to_string()),
                None,
                None,
                None,
                None,
                None,
                None,
            );
            let request = test_support::request(&id, "test::src", "test::dst", None);
            runtime.block_on(test_support::observe_request(&engine, &first, request));
            close(&registry, &first);
            let observer = registry.get(&id).unwrap();
            let (second, _second_socket) = worker_in_session(&engine, None, Some("ops"));
            let name = if may_hold { "billing" } else { "ops" };
            let (third, _third_socket) = worker_in_session(&engine, None, Some(name));
            let reattach = |from: &WorkerConnection, to: &WorkerConnection| {
                let token = from.reattach_token.to_string();
                runtime.block_on(registry.reattach(&engine, from.id, Some(&token), to))
            };
            let connected = || observer.with_flags(|flags| flags.observing_connected);
            let barrier = Barrier::new(2);
            let resumed = std::thread::scope(|scope| {
                scope.spawn(|| {
                    interleave::enable(seed);
                    barrier.wait();
                    reattach(&first, &second);
                });
                let next = scope.spawn(|| {
                    let _entered = runtime.enter();
                    barrier.wait();
                    for _ in 0..seed >> 52 {
                        std::hint::spin_loop();
                    }
                    close(&registry, &second);
                    reattach(&second, &third);
                    connected()
                });
                next.join().unwrap()
            });
            assert!(
                !resumed || may_hold,
                "round {round}: resumed without the name"
            );
            if resumed {
                assert_eq!(
                    observer.state(),
                    ObserverState::Active,
                    "round {round}: refused after the next connection had it"
                );
            }
            registry.dispose(&observer, observe_codes::EXPIRED, "the round ended");
        }
    }

    /// The end of a grace period racing another close of its connection: an
    /// observer still suspended once that close started its own grace period
    /// waits for the end of that one. Threads pause at random inside both.
    #[test]
    fn an_ending_grace_period_disposes_nothing_once_another_close_replaced_it() {
        use std::sync::Barrier;

        use super::super::interleave;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        for round in 0..500u64 {
            let seed = (round + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let id = format!("obs-{round}");
            let (worker, _socket) = test_support::worker(&engine);
            let request = test_support::request(&id, "test::src", "test::dst", None);
            runtime.block_on(test_support::observe_request(&engine, &worker, request));
            close(&registry, &worker);
            let observer = registry.get(&id).unwrap();
            let ending = registry.departed.get(&worker.id).unwrap().deadline;
            let barrier = Barrier::new(2);
            let waits = std::thread::scope(|scope| {
                scope.spawn(|| {
                    let _entered = runtime.enter();
                    interleave::enable(seed);
                    barrier.wait();
                    registry.grace_due(worker.id, ending);
                });
                let closing = scope.spawn(|| {
                    let _entered = runtime.enter();
                    interleave::enable(seed.rotate_left(32));
                    barrier.wait();
                    close(&registry, &worker);
                    observer.state() == ObserverState::Suspended
                });
                closing.join().unwrap()
            });
            if waits {
                assert_eq!(
                    observer.state(),
                    ObserverState::Suspended,
                    "round {round}: disposed in the new grace period"
                );
                registry.grace_elapsed(worker.id);
            }
            assert_eq!(observer.state(), ObserverState::Disposed, "round {round}");
        }
    }

    /// Each `observe` handled after its connection's teardown closes the
    /// connection again. The disposals of an earlier grace period wait in the
    /// record once, however many follow.
    #[tokio::test]
    async fn repeated_closes_keep_each_expired_disposal_once() {
        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (first, _socket) = test_support::worker(&engine);
        let gone = test_support::request("gone", "test::src", "test::dst", None);
        test_support::observe_request(&engine, &first, gone).await;
        registry.dispose(
            &registry.get("gone").unwrap(),
            observe_codes::MAX_FIRES,
            "the observer fired 1 times, its max_fires",
        );
        first.cleanup_claimed.store(true, Ordering::SeqCst);
        registry.connection_closed(first.id, first.reattach_token);
        registry.grace_elapsed(first.id);
        for n in 0..5 {
            let late = test_support::request(&format!("late-{n}"), "test::src", "test::dst", None);
            registry.observe(&engine, &first, late).await;
        }
        let kept: Vec<String> = registry
            .departed
            .get(&first.id)
            .unwrap()
            .disposed
            .iter()
            .map(|(id, _)| id.to_string())
            .collect();
        assert_eq!(kept, ["gone"]);
    }

    /// A `Reattach` can move an observer before the second close withdrew it
    /// from its host. The host still has it, so it is not announced again, and
    /// an observer created after it does not wait behind it to return.
    #[tokio::test]
    async fn an_observer_moved_with_its_announcement_holds_up_no_later_one() {
        use crate::protocol::Message;

        let engine = engine_with_functions();
        let registry = engine.observers.clone();
        let (host, mut host_socket) = test_support::worker_with(&engine, &["observe.v1"]);
        let register: Message = serde_json::from_value(serde_json::json!({
            "type": "registerfunction",
            "id": "hosted::src",
        }))
        .unwrap();
        engine.router_msg(&host, &register).await.unwrap();

        let (first, _first_socket) = test_support::worker(&engine);
        let kept = test_support::request("kept", "test::src", "test::dst", None);
        test_support::observe_request(&engine, &first, kept).await;
        registry.connection_closed(first.id, first.reattach_token);
        let hosted = |id: &str| test_support::request(id, "hosted::src", "test::dst", None);
        registry.observe(&engine, &first, hosted("slow")).await;
        let (other, _other_socket) = test_support::worker(&engine);
        registry.observe(&engine, &other, hosted("later")).await;

        let (second, _second_socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, first.id, Some(&token), &second)
                .await
        );
        let slow = registry.get("slow").unwrap();
        assert_eq!(slow.observing_connection(), second.id);
        assert!(slow.with_flags(|flags| flags.announced.is_some() && !flags.returning));

        registry.connection_closed(other.id, other.reattach_token);
        received(&mut host_socket);
        let (back, _back_socket) = test_support::worker(&engine);
        let token = other.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, other.id, Some(&token), &back)
                .await
        );
        let added: Vec<String> = received(&mut host_socket)
            .into_iter()
            .filter_map(|message| match message {
                Message::ObserverAdded { observer, .. } => Some(observer.id),
                _ => None,
            })
            .collect();
        assert_eq!(added, ["later"]);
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
            let until = registry.tombstones.get(first.id, "obs").unwrap().until;
            registry.set_config(long.clone());
            registry.connection_closed(first.id, first.reattach_token);
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(until <= Instant::now(), "the original tombstone expired");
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
        assert!(registry.tombstones.is_empty(), "no tombstone moved");
        registry.unobserve(second.id, "obs");
        assert!(registry.get("obs").is_none());
        registry.connection_closed(second.id, second.reattach_token);
        assert!(registry.departed.is_empty());
        assert!(registry.tombstones.is_empty());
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

    /// The drain has dequeued a replay, but teardown saves its disposal
    /// before the drain looks it up. The next connection needs the same
    /// answer even if the old connection never received it.
    #[tokio::test]
    async fn a_buffered_replay_after_close_does_not_recreate_an_expired_observer() {
        use crate::protocol::Message;

        let engine = engine_with_functions();
        let registry = &engine.observers;
        let (first, _socket) = test_support::worker(&engine);
        let request = test_support::request("watch", "test::src", "test::dst", None);
        test_support::observe_request(&engine, &first, request.clone()).await;
        registry.connection_closed(first.id, first.reattach_token);
        registry.dispose(
            &registry.get("watch").unwrap(),
            observe_codes::EXPIRED,
            "expired",
        );

        let (second, _second_socket) = test_support::worker(&engine);
        let token = first.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, first.id, Some(&token), &second)
                .await
        );
        second.cleanup_claimed.store(true, Ordering::SeqCst);
        registry.connection_closed(second.id, second.reattach_token);
        registry.observe(&engine, &second, request.clone()).await;
        assert!(
            registry.get("watch").is_none(),
            "the drain recreated the observer"
        );

        let (third, mut socket) = test_support::worker(&engine);
        let token = second.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, second.id, Some(&token), &third)
                .await
        );
        registry.observe(&engine, &third, request).await;
        match received(&mut socket).as_slice() {
            [
                Message::ObserveResult {
                    state: ObserverState::Disposed,
                    error: Some(reason),
                    ..
                },
            ] => assert_eq!(reason.code, observe_codes::EXPIRED),
            other => panic!("expected the expiry on replay, got {other:?}"),
        }
        assert!(registry.get("watch").is_none());
    }

    /// A worker that took an observer over knows it by the id it gave itself:
    /// a disposal lost with its connection answers the replay of that id.
    #[tokio::test]
    async fn a_disposal_after_a_takeover_answers_the_id_the_replacement_gave() {
        use crate::protocol::Message;

        let engine = engine_with_functions();
        let registry = &engine.observers;
        let [own, given] = [(); 2].map(|()| uuid::Uuid::new_v4().to_string());
        let request = |id: &str| test_support::request(id, "test::src", "test::dst", None);
        let (old, _old_socket) = test_support::worker(&engine);
        test_support::observe_request(&engine, &old, request(&own)).await;
        let (next, _next_socket) = test_support::worker(&engine);
        registry.hand_over(old.id, next.id);
        registry.observe(&engine, &next, request(&given)).await;
        registry.handed_over(old.id, old.reattach_token, next.id);
        let observer = registry.get(&given).expect("taken over");
        assert_eq!(observer.id, own);
        assert_eq!(observer.observing_connection(), next.id);

        registry.connection_closed(next.id, next.reattach_token);
        registry.dispose(&observer, observe_codes::EXPIRED, "expired");
        let (back, mut socket) = test_support::worker(&engine);
        let token = next.reattach_token.to_string();
        assert!(
            registry
                .reattach(&engine, next.id, Some(&token), &back)
                .await
        );
        registry.observe(&engine, &back, request(&given)).await;
        match received(&mut socket).as_slice() {
            [
                Message::ObserveResult {
                    id,
                    state: ObserverState::Disposed,
                    error: Some(reason),
                    ..
                },
            ] => {
                assert_eq!(*id, given);
                assert_eq!(reason.code, observe_codes::EXPIRED);
            }
            other => panic!("expected the expiry on replay, got {other:?}"),
        }
        assert!(registry.is_empty(), "the replay created nothing");
    }

    /// A→B→C with A still open: B leaving does not cut A off from C.
    #[tokio::test]
    async fn a_replacement_that_leaves_keeps_the_links_of_those_before_it() {
        let engine = engine_with_functions();
        let observers = &engine.observers;
        let [a, b, c] = [(); 3].map(|()| uuid::Uuid::new_v4());
        observers.hand_over(a, b);
        observers.hand_over(b, c);
        observers.connection_closed(b, uuid::Uuid::new_v4());
        assert!(observers.was_replaced_by(a, c));
    }

    /// Two closes at once must not leave the first worker linked to one of them.
    #[tokio::test]
    async fn replaced_workers_closing_at_once_keep_the_first_one_linked() {
        let engine = engine_with_functions();
        let observers = &engine.observers;
        for seed in 0..500u64 {
            let [a, b, c, d] = [(); 4].map(|()| uuid::Uuid::new_v4());
            observers.hand_over(a, b);
            observers.hand_over(b, c);
            observers.hand_over(c, d);
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|threads| {
                for (n, closing) in [b, c].into_iter().enumerate() {
                    let start = &start;
                    threads.spawn(move || {
                        crate::observer::interleave::enable(seed * 2 + n as u64 * 7919);
                        start.wait();
                        observers.connection_closed(closing, uuid::Uuid::new_v4());
                    });
                }
            });
            assert!(observers.was_replaced_by(a, d), "seed {seed}");
        }
    }

    /// An ack kept from the previous host of a function is not the new one's answer.
    #[tokio::test]
    async fn an_ack_kept_from_the_previous_host_is_still_awaited_when_withdrawn() {
        let engine = engine_with_functions();
        let (worker, _socket) = test_support::worker(&engine);
        engine
            .observers
            .observe(
                &engine,
                &worker,
                test_support::request("obs", "test::src", "test::dst", None),
            )
            .await;
        let observer = engine.observers.get("obs").expect("observed");
        engine.observers.update(&observer, |flags| {
            flags.owner_acked = true;
            flags.ack_kept = true;
        });
        let (_, _, acked, _) = observer.take_announcement();
        assert!(!acked);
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
        assert!(registry.tombstones.get(intruder.id, "obs").is_none());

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
        let tombstone = registry.tombstones.get(second.id, "obs").unwrap();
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
}
