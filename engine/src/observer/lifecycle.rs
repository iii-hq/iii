// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Observer states and transitions (protocol.md §3.3).
//!
//! An observer's state is never set directly. It is derived from a few facts
//! (is its observing worker connected, is its function registered, is its
//! target registered, did it fail, was it disposed) every time one of them
//! changes, so two causes overlapping — the observing worker gone *and* the
//! target unregistered — resolve the same way whatever order they arrive in.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
    time::Instant,
};

use iii_filter::Filter;
use serde_json::Value;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    FnKey, Held, ObserverRegistry,
    dispatch::{Completed, QueueBudget},
};
use crate::{
    engine::Outbound,
    protocol::{Capture, ErrorBody, Message, ObserverAgent, ObserverState, observe_codes},
};

/// What an activation ships to the target, and which outcomes fire it, from
/// the observer's `capture`.
///
/// `input` and `output` fire on success, `error` fires on error; `caller`
/// and `metadata` only add to the payload. A non-empty `capture` must name at
/// least one of `input`, `output`, `error` ([`CaptureSet::resolve`]); `[]`
/// means a success carrying the top-level fields only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CaptureSet {
    pub input: bool,
    pub output: bool,
    pub error: bool,
    pub caller: bool,
    pub metadata: bool,
    /// Fires on a success / an error.
    pub on_success: bool,
    pub on_error: bool,
}

impl CaptureSet {
    /// What an observer that names no `capture` captures:
    /// [`crate::protocol::default_capture`].
    pub const DEFAULT: Self = Self {
        input: true,
        output: true,
        error: false,
        caller: true,
        metadata: false,
        on_success: true,
        on_error: false,
    };

    /// What an engine-owned observer that hands its target the input alone
    /// captures (decision 59): the input, on success; its host ships nothing
    /// else.
    pub const INPUT_ONLY: Self = Self {
        input: true,
        output: false,
        error: false,
        caller: false,
        metadata: false,
        on_success: true,
        on_error: false,
    };

    /// What `capture: []` means: a success, with the top-level fields only.
    pub const EMPTY: Self = Self {
        input: false,
        output: false,
        error: false,
        caller: false,
        metadata: false,
        on_success: true,
        on_error: false,
    };

    /// Known values only: `observe` refuses unknown ones before this runs.
    /// `[]` is [`Self::EMPTY`]; otherwise each outcome fires when a field
    /// that fires on it is captured.
    pub fn from_list(list: &[Capture]) -> Self {
        if list.is_empty() {
            return Self::EMPTY;
        }
        let mut set = Self::default();
        for capture in list {
            match capture {
                Capture::Input => set.input = true,
                Capture::Output => set.output = true,
                Capture::Error => set.error = true,
                Capture::Caller => set.caller = true,
                Capture::Metadata => set.metadata = true,
                Capture::Unknown(_) => {}
            }
        }
        set.on_success = set.input || set.output;
        set.on_error = set.error;
        set
    }

    /// [`Self::from_list`] behind the gate: a non-empty `capture` that fires
    /// on nothing (only `caller` / `metadata`) is refused.
    pub fn resolve(list: &[Capture]) -> Result<Self, String> {
        let set = Self::from_list(list);
        if !set.on_success && !set.on_error {
            return Err(
                "`source.capture` must name at least one of `input`, `output`, `error` \
                 (or be `[]`): `caller` and `metadata` alone fire on nothing"
                    .to_string(),
            );
        }
        Ok(set)
    }

    /// The `on` a host without `observe.v2` (0.25) reads from an observer's
    /// announcement, since it decides the outcomes that fire from it alone:
    /// `error` or `complete`, or none for success, its default. Deprecated
    /// with those hosts.
    pub fn legacy_on(self) -> Option<&'static str> {
        match (self.on_success, self.on_error) {
            (_, false) => None,
            (true, true) => Some("complete"),
            (false, true) => Some("error"),
        }
    }

    /// Whether an invocation that ended in success (or not) fires the target.
    pub fn fires(self, success: bool) -> bool {
        if success {
            self.on_success
        } else {
            self.on_error
        }
    }

    /// The parts the host of the observed function sends the engine for an
    /// observer: what it captures, and the input an engine-internal observer
    /// hands its target, which the engine has no other way to get for a call
    /// the host reports.
    pub fn with_delivered(mut self, deliver: &Deliver) -> Self {
        match deliver {
            Deliver::Payload => {}
            Deliver::Input => self.input = true,
            Deliver::Output => self.output = true,
        }
        self
    }

    pub fn to_list(self) -> Vec<Capture> {
        [
            (self.input, Capture::Input),
            (self.output, Capture::Output),
            (self.error, Capture::Error),
            (self.caller, Capture::Caller),
            (self.metadata, Capture::Metadata),
        ]
        .into_iter()
        .filter_map(|(on, capture)| on.then_some(capture))
        .collect()
    }
}

/// What the target's first argument is. Engine-internal, never a new-style
/// wire field: observers made by `observe` receive the payload; the engine's
/// own observers receive the observed input alone; an older SDK's
/// `deliver: input` / `deliver: output` is translated to [`Self::Input`] /
/// [`Self::Output`] (decision 60).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Deliver {
    #[default]
    Payload,
    Input,
    /// The observed output alone, `null` when there is none (on a failure
    /// too), as v0.25's `deliver: output`.
    Output,
}

/// Decision 60: an older SDK's `source.on` / `source.deliver`, translated at
/// registration (the first `observe` and every replay) into what the
/// observer does: `None` when the source carries neither and `always` is
/// unset. Decision 60: `always` is set for a worker that did not declare
/// `observe.capture` (an rc or 0.25 SDK), whose every source keeps the old
/// semantics, `on` and `deliver` or not.
///
/// Firing comes from `on` alone (absent or `success`: successes; `error`:
/// failures; `complete`: both), set directly rather than through
/// [`CaptureSet::resolve`], since an old capture such as `[caller]` was
/// valid with any `on`. The payload carries exactly the `capture` list (the
/// old default `[input, output, caller]` when absent). `deliver` absent or
/// `envelope` is the payload, `input` / `output` the raw value. Any other
/// value of either is an error message for `INVALID_ARGS`.
pub(crate) fn translate_legacy(
    on: Option<&Value>,
    deliver: Option<&Value>,
    capture: Option<&[Capture]>,
    always: bool,
) -> Result<Option<(CaptureSet, Deliver)>, String> {
    if on.is_none() && deliver.is_none() && !always {
        return Ok(None);
    }
    let (on_success, on_error) = match on {
        None => (true, false),
        Some(value) => match value.as_str() {
            Some("success") => (true, false),
            Some("error") => (false, true),
            Some("complete") => (true, true),
            _ => {
                return Err(format!(
                    "`source.on` must be `success`, `error` or `complete`, not {value} \
                     (deprecated: use `source.capture`)"
                ));
            }
        },
    };
    let deliver = match deliver {
        None => Deliver::Payload,
        Some(value) => match value.as_str() {
            Some("envelope") => Deliver::Payload,
            Some("input") => Deliver::Input,
            Some("output") => Deliver::Output,
            _ => {
                return Err(format!(
                    "`source.deliver` must be `envelope`, `input` or `output`, not {value} \
                     (deprecated: use `source.capture`)"
                ));
            }
        },
    };
    let mut set = match capture {
        None => CaptureSet::DEFAULT,
        Some(list) => CaptureSet::from_list(list),
    };
    set.on_success = on_success;
    set.on_error = on_error;
    Ok(Some((set, deliver)))
}

/// The new-style `capture` closest to a translated observer, for its
/// deprecation warning: what fires on its outcomes, plus what its payload
/// carries.
pub(crate) fn capture_replacing(set: CaptureSet, deliver: Deliver) -> Vec<Capture> {
    let mut new = match deliver {
        Deliver::Payload => set,
        Deliver::Input => CaptureSet {
            input: true,
            ..CaptureSet::default()
        },
        Deliver::Output => CaptureSet {
            output: true,
            ..CaptureSet::default()
        },
    };
    if set.on_success && !new.input && !new.output {
        new.input = deliver != Deliver::Output;
        new.output = deliver == Deliver::Output;
    }
    if !set.on_success {
        new.output = false;
        if deliver != Deliver::Input {
            new.input = false;
        }
    }
    new.error |= set.on_error;
    new.to_list()
}

/// An observer's spec as its observing worker asked for it, with the defaults
/// applied, the namespaces resolved and the filters normalized: a replay with
/// the same id must carry an equal one (`OBSERVER_ID_CONFLICT` otherwise), and
/// spelling out a default is not a different spec.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ObserveSpec {
    pub function: FnKey,
    pub target: FnKey,
    pub args: Value,
    pub filters: Value,
    /// With the outcomes it fires on: a translated `on` is part of the spec.
    pub capture: CaptureSet,
    pub deliver: Deliver,
    pub metadata: Option<Value>,
    pub max_fires: Option<u64>,
    pub expires_in_ms: Option<u64>,
    pub max_in_flight: u32,
    pub agent: Option<ObserverAgent>,
}

#[derive(Debug, Clone)]
pub(crate) struct Policy {
    pub max_fires: Option<u64>,
    pub expires_in_ms: Option<u64>,
    pub expires_at: Option<Instant>,
    pub max_in_flight: u32,
    pub max_queue: usize,
}

/// The facts an observer's state is derived from.
#[derive(Debug, Clone)]
pub(crate) struct Flags {
    pub observing_connected: bool,
    pub function_available: bool,
    pub target_available: bool,
    /// The function's host has the observer: it acked it, or the host does
    /// not speak observe (an older SDK, engine-hosted, HTTP-invoked), so there
    /// is nothing to wait for. `active` needs it (protocol.md §3.3).
    pub owner_acked: bool,
    /// `owner_acked` is the previous host's: the worker that replaces it was
    /// told about the observer and has yet to ack it.
    pub ack_kept: bool,
    /// Reattached and waiting for its target before its owner hears about it
    /// again. Returning observers of one function are announced in creation
    /// order, so a later one waits behind an earlier unavailable target.
    pub returning: bool,
    /// Its tier refuses a function that its args name, or that function is not there yet: the
    /// owner does not have the observer.
    pub withheld: bool,
    /// Whether it ever was `withheld`.
    pub was_withheld: bool,
    /// How the current owner was told about the observer
    /// (`functionregistered` or `observeradded`); `None` while it was not.
    /// An ack or an ack timeout counts only for the announcement it answers,
    /// checked under the same lock that a re-announcement takes.
    pub announced: Option<Announcement>,
    /// The owner rejected the observer itself, so it never added it and
    /// needs no `observerremoved`.
    pub rejected_by_owner: bool,
    /// Set the first time the observer is active: a target that goes away
    /// after that suspends it, one that was never there keeps it pending.
    pub activated_once: bool,
    pub failed: Option<Arc<ErrorBody>>,
    pub disposed: Option<Arc<ErrorBody>>,
    /// Its disposal leaves a tombstone (see [`Tombstone`]): not when its
    /// observing worker asked for it, since that worker replays no handle it
    /// disposed.
    pub tombstone: bool,
}

impl Flags {
    /// Whether the announced owner has still to answer.
    pub(crate) fn awaits_ack(&self) -> bool {
        !self.owner_acked || self.ack_kept
    }

    /// The state these facts give, and why. Nothing is allocated: the
    /// reason is built from [`Why`] when it is read.
    fn state(&self, fx_denied: bool) -> (ObserverState, Why) {
        if self.disposed.is_some() {
            return (ObserverState::Disposed, Why::Disposed);
        }
        if self.failed.is_some() {
            return (ObserverState::Error, Why::Failed);
        }
        if !self.observing_connected {
            return (ObserverState::Suspended, Why::Disconnected);
        }
        if !self.function_available {
            return (ObserverState::Pending, Why::OwnerUnavailable);
        }
        if !self.target_available {
            let state = if self.activated_once {
                ObserverState::Suspended
            } else {
                ObserverState::Pending
            };
            return (state, Why::TargetUnavailable);
        }
        if fx_denied {
            return (ObserverState::Pending, Why::FxDenied);
        }
        if !self.owner_acked {
            // Waiting for the owner's `observerack`.
            return (ObserverState::Pending, Why::Nothing);
        }
        (ObserverState::Active, Why::Nothing)
    }
}

/// Why an observer is in its state: what its state reason is built from
/// ([`Observer::reason`]). The reason for a fixed `Why` stays the same,
/// except for `FxDenied`, whose policy error may change on recheck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// No reason: `active`, or `pending` its owner's ack.
    Nothing,
    /// `flags.disposed`.
    Disposed,
    /// `flags.failed`.
    Failed,
    /// `OBSERVER_DISCONNECTED`.
    Disconnected,
    /// `OWNER_UNAVAILABLE`.
    OwnerUnavailable,
    /// `TARGET_UNAVAILABLE`.
    TargetUnavailable,
    /// `status.fx_pending`: retryable when endpoint evidence or policy changes.
    FxDenied,
}

struct Status {
    flags: Flags,
    fx_pending: Option<ErrorBody>,
    state: ObserverState,
    why: Why,
    /// Who observes, read with the state (a transition tells this
    /// connection) and changed under the same lock (a `Reattach`).
    observing: Observing,
    /// The change to `active` that nobody was told yet.
    untold: Option<Untold>,
    /// Numbers the changes to `active`.
    activations: u32,
}

/// A change to `active` is told once the observer is in its function's
/// active set: a call that its worker makes after it hears `active` finds it
/// there. A later change tells it first, so the order stays, but one to
/// `pending` during the creation, which is told in its place.
#[derive(Clone, Copy)]
struct Untold {
    activation: u32,
    /// The connection whose `observe` it answers (`observeresult`), when the
    /// observer is `active` from its creation.
    answers: Option<Uuid>,
}

impl Status {
    fn hold_back(&mut self, answers: Option<Uuid>) {
        self.activations = self.activations.wrapping_add(1);
        self.untold = Some(Untold {
            activation: self.activations,
            answers,
        });
    }

    /// The state as it was told: `pending` until its `active` is.
    fn told(&self) -> ObserverState {
        match self.untold {
            Some(_) => ObserverState::Pending,
            None => self.state.clone(),
        }
    }

    fn refresh_fx(&mut self, registry: &ObserverRegistry, observer: &Observer) -> bool {
        let named = self.refresh_withheld(registry, observer);
        let reason = if self.is_live() && self.flags.target_available {
            registry
                .pending_fx_reason(observer, &self.observing)
                .or(named)
        } else {
            None
        };
        self.set_fx_pending(reason)
    }

    /// As [`Self::refresh_fx`], for the functions that the args name only: an observer that is not
    /// waiting for its tier is checked on each activation.
    fn refresh_named_fx(&mut self, registry: &ObserverRegistry, observer: &Observer) -> bool {
        let reason = self.refresh_withheld(registry, observer);
        self.set_fx_pending(reason)
    }

    fn is_live(&self) -> bool {
        self.flags.observing_connected
            && self.flags.function_available
            && self.flags.failed.is_none()
            && self.flags.disposed.is_none()
    }

    fn refresh_withheld(
        &mut self,
        registry: &ObserverRegistry,
        observer: &Observer,
    ) -> Option<ErrorBody> {
        let reason = self
            .is_live()
            .then(|| registry.named_fx_reason(observer, self.observing.connection))
            .flatten();
        self.flags.withheld = reason.is_some();
        self.flags.was_withheld |= self.flags.withheld;
        reason
    }

    fn set_fx_pending(&mut self, reason: Option<ErrorBody>) -> bool {
        let previous = std::mem::replace(&mut self.fx_pending, reason);
        match (previous.as_ref(), self.fx_pending.as_ref()) {
            (Some(old), Some(new)) => {
                old.code != new.code || old.message != new.message || old.details != new.details
            }
            (None, None) => false,
            _ => true,
        }
    }

    /// The state reason of `observer`, whose status this is.
    fn reason(&self, observer: &Observer) -> Option<ErrorBody> {
        match self.why {
            Why::Nothing => None,
            Why::Disposed => self.flags.disposed.as_deref().cloned(),
            Why::Failed => self.flags.failed.as_deref().cloned(),
            Why::FxDenied => self.fx_pending.clone(),
            Why::Disconnected => Some(ErrorBody::new(
                observe_codes::OBSERVER_DISCONNECTED,
                "the observing worker disconnected; the observer is kept until it reattaches or \
                 the grace period ends",
            )),
            Why::OwnerUnavailable => Some(ErrorBody::new(
                observe_codes::OWNER_UNAVAILABLE,
                format!(
                    "no worker hosts `{}` in namespace `{}`",
                    observer.function.1, observer.function.0
                ),
            )),
            Why::TargetUnavailable => Some(ErrorBody::new(
                observe_codes::TARGET_UNAVAILABLE,
                format!(
                    "the target `{}` is not registered in namespace `{}`",
                    observer.target.1, observer.target.0
                ),
            )),
        }
    }

    /// Whether the state reason's code is `code`, read without building it.
    fn reason_is(&self, code: &str) -> bool {
        match self.why {
            Why::Nothing => false,
            Why::Disposed => self.flags.disposed.as_ref().is_some_and(|r| r.code == code),
            Why::Failed => self.flags.failed.as_ref().is_some_and(|r| r.code == code),
            Why::FxDenied => self.fx_pending.as_ref().is_some_and(|r| r.code == code),
            Why::Disconnected => code == observe_codes::OBSERVER_DISCONNECTED,
            Why::OwnerUnavailable => code == observe_codes::OWNER_UNAVAILABLE,
            Why::TargetUnavailable => code == observe_codes::TARGET_UNAVAILABLE,
        }
    }
}

/// Who observes: the connection that created the observer (re-parented on
/// `Reattach`), the worker name and namespace that connection registered
/// with, and the RBAC session it was authorized under, which every later
/// registration of the observed function or the target is checked against
/// again. The name and namespace identify the worker: a new connection
/// under both may replace the observer while its connection is away
/// (decision 51).
#[derive(Clone)]
pub(crate) struct Observing {
    pub connection: Uuid,
    pub worker_name: Option<Arc<str>>,
    pub namespace: Arc<str>,
    pub session: Option<Arc<crate::workers::worker::rbac_session::Session>>,
    /// `connection` has the observer's `observeresult` (its creation's, or
    /// the answer to its replay there): it hears the observer's disposal
    /// after that answer, in order. `false` from a `Reattach` until the
    /// replay is answered.
    pub answered: bool,
}

impl Observing {
    /// The observing worker: its connection, name and namespace.
    pub(crate) fn worker(&self) -> super::context::ObservingWorker {
        super::context::ObservingWorker {
            connection: self.connection,
            name: self.worker_name.clone(),
            namespace: self.namespace.clone(),
        }
    }
}

/// Disposed observers remembered at most (see `Tombstone`).
pub(crate) const MAX_TOMBSTONES: usize = 10_000;

/// A disposed observer, remembered for `observers.observer_grace_ms`: its
/// observing worker replaying it learns why it is gone instead of creating it
/// again with fresh counters.
///
/// A worker replays its observers on a new connection, after a `Reattach`
/// (which moves the tombstone to it). A connection that heard the
/// `disposed` replays nothing more of it: an `observe` of the id from it is
/// a new observer (decision 56).
pub(crate) struct Tombstone {
    pub connection: Uuid,
    pub reason: Arc<ErrorBody>,
    pub until: Instant,
    /// `connection` heard the disposal after the observer's `observeresult`
    /// there, or had the disposal as the answer to its replay: it replays
    /// nothing more of it, so its next `observe` of the id is a new
    /// observer. A `Reattach` that moves the tombstone to a new connection
    /// clears it: the disposal may have been lost with the earlier one.
    pub heard: bool,
}

impl Tombstone {
    /// Whether this tombstone answers an `observe` of its id from
    /// `connection`: one from the observer's own worker, on a connection
    /// that has not heard the disposal, before it expires.
    pub(crate) fn answers(&self, connection: Uuid, now: Instant) -> bool {
        self.connection == connection && !self.heard && self.until > now
    }
}

/// Observers held in `Expired` records at most, across all of them.
pub(crate) const MAX_EXPIRED_OBSERVERS: usize = 10_000;

/// An observing connection whose grace period ended, remembered for
/// `observers.disposed_retention_ms`: a worker that reattaches later,
/// presenting `token`, has its replayed observers answered with their
/// disposal instead of creating them again with fresh counters.
pub(crate) struct Expired {
    pub token: Uuid,
    /// Each observer the connection owned, with why it was disposed.
    pub disposed: Vec<(Arc<str>, Arc<ErrorBody>)>,
    pub until: Instant,
}

/// `Expired` records by expiry, oldest first, and the observers they hold.
#[derive(Default)]
pub(crate) struct ExpiredOrder {
    pub queue: std::collections::VecDeque<(Instant, Uuid, usize)>,
    /// Observers counted in `queue`; a record a reattach consumed still
    /// counts until its entry is dropped.
    pub held: usize,
}

/// Activations started for one observer, by `delivery` label, and what was
/// last exported of each: `iii.observer.activations.total` follows from them
/// as it does from the drop counters (see [`DropCounters::unexported`]), one
/// atomic add per activation instead of a metric record.
#[derive(Debug, Default)]
pub(crate) struct ActivationCounters {
    counts: [AtomicU64; 3],
    exported: [AtomicU64; 3],
}

impl ActivationCounters {
    const DELIVERIES: [&'static str; 3] = ["engine", "host", "observer_call"];

    pub(crate) fn count(&self, delivery: &str) {
        let at = Self::DELIVERIES
            .iter()
            .position(|known| *known == delivery)
            .unwrap_or(0);
        self.counts[at].fetch_add(1, Ordering::Relaxed);
    }

    /// The activations counted since the last call, by delivery. One caller
    /// at a time, as for the drops.
    pub(crate) fn unexported(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        Self::DELIVERIES
            .into_iter()
            .zip(self.counts.iter().zip(&self.exported))
            .filter_map(|(delivery, (count, exported))| {
                let total = count.load(Ordering::Relaxed);
                let before = exported.swap(total, Ordering::Relaxed);
                (total > before).then_some((delivery, total - before))
            })
    }
}

/// What an observer reads of the input of the calls it observes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InputReads {
    /// Nothing: it neither captures nor delivers the input, nor filters on
    /// it.
    Nothing,
    /// The top-level fields its filters read (sorted, each once), and no
    /// more: it neither captures nor delivers the input.
    Fields(Box<[Box<str>]>),
    /// All of it.
    Whole,
}

impl InputReads {
    pub(crate) fn of(capture: CaptureSet, deliver: &Deliver, filter: &Filter) -> Self {
        if capture.input || *deliver == Deliver::Input {
            return Self::Whole;
        }
        if !filter.roots().input {
            return Self::Nothing;
        }
        match filter.input_fields() {
            Some(fields) if !fields.is_empty() => Self::Fields(fields.into()),
            Some(_) => Self::Nothing,
            None => Self::Whole,
        }
    }
}

/// Events dropped for one observer, by drop reason (protocol.md §4).
#[derive(Debug, Default)]
pub(crate) struct DropCounters {
    pub inactive: AtomicU64,
    pub loop_guard: AtomicU64,
    pub max_fires: AtomicU64,
    pub overflow: AtomicU64,
    pub reporter_not_owner: AtomicU64,
    /// The invocation was cancelled (its caller gave up, e.g. an activation
    /// timeout) before its result could be evaluated.
    pub cancelled: AtomicU64,
    /// A report item naming the observer was malformed (an unknown
    /// `status`), or reported a routed call.
    pub invalid_report: AtomicU64,
    /// The event alone was larger than a limit it must fit in whole: what
    /// the engine holds for observers, or what the target worker receives.
    /// No amount of waiting makes room for it, unlike `OVERFLOW`.
    pub too_large: AtomicU64,
    /// A fire-and-forget call through the observer from a connection that
    /// does not host its function.
    pub not_function_owner: AtomicU64,
    /// A fire-and-forget call through the observer while it was not active.
    pub observer_not_active: AtomicU64,
    /// Each counter's value when it last went to the metric, in
    /// [`Self::counters`] order (see [`Self::unexported`]).
    exported: [AtomicU64; 10],
}

impl DropCounters {
    fn counters(&self) -> [(&'static str, &AtomicU64); 10] {
        [
            (observe_codes::INACTIVE, &self.inactive),
            (observe_codes::LOOP_GUARD, &self.loop_guard),
            (observe_codes::MAX_FIRES, &self.max_fires),
            (observe_codes::OVERFLOW, &self.overflow),
            (observe_codes::REPORTER_NOT_OWNER, &self.reporter_not_owner),
            (CANCELLED, &self.cancelled),
            (INVALID_REPORT, &self.invalid_report),
            (observe_codes::TOO_LARGE, &self.too_large),
            (observe_codes::NOT_FUNCTION_OWNER, &self.not_function_owner),
            (
                observe_codes::OBSERVER_NOT_ACTIVE,
                &self.observer_not_active,
            ),
        ]
    }

    pub fn snapshot(&self) -> BTreeMap<String, u64> {
        self.counters()
            .into_iter()
            .map(|(reason, count)| (reason.to_string(), count.load(Ordering::Relaxed)))
            .filter(|(_, count)| *count > 0)
            .collect()
    }

    /// The drops counted since the last call, by reason: what
    /// `iii.observer.dropped.total` has not been told yet. One caller at a
    /// time (the registry's export task, or the observer's drop).
    pub(crate) fn unexported(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        self.counters()
            .into_iter()
            .zip(&self.exported)
            .filter_map(|((reason, count), exported)| {
                let total = count.load(Ordering::Relaxed);
                let before = exported.swap(total, Ordering::Relaxed);
                (total > before).then_some((reason, total - before))
            })
    }
}

/// Drop reason for an observed invocation cancelled before its result was
/// known (not in protocol.md §4, which has no such case).
pub(crate) const CANCELLED: &str = "CANCELLED";

/// Drop reason for report items that do not decode, carry a `status` this
/// engine does not know, or report a routed call (decision 38).
pub(crate) const INVALID_REPORT: &str = "INVALID_REPORT";

/// Activations that started and did not complete, by reason. Not drops: the
/// event reached the target, or was on its way.
#[derive(Debug, Default)]
pub(crate) struct FailureCounters {
    /// No answer within `observers.activation_timeout_ms`.
    pub timeout: AtomicU64,
    /// The target was gone when the activation started, or went away before
    /// answering.
    pub target_unavailable: AtomicU64,
    /// The observer's FX policy did not authorize delivery.
    pub fx_denied: AtomicU64,
    /// The target answered with an error.
    pub target_error: AtomicU64,
}

/// What an observer counts once it does something: the events it dropped,
/// the activations it started and those that failed, and when it last
/// logged a warning. Made the first time it counts anything, so an observer
/// that never fired nor dropped an event holds none.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub drops: DropCounters,
    pub activations: ActivationCounters,
    pub failures: FailureCounters,
    pub last_loop_warn_ms: AtomicU64,
    /// When a `TOO_LARGE` drop was last logged (see
    /// [`super::dispatch::drop_too_large`]).
    pub last_too_large_warn_ms: AtomicU64,
}

/// Activation failure reasons (`iii.observer.activation.failures.total`).
pub(crate) mod failure_reasons {
    pub const TIMEOUT: &str = "TIMEOUT";
    pub const TARGET_UNAVAILABLE: &str = "TARGET_UNAVAILABLE";
    pub const TARGET_ERROR: &str = "TARGET_ERROR";
    pub const FX_DENIED: &str = "FX_DENIED";
}

impl FailureCounters {
    pub fn count(&self, reason: &str) {
        let counter = match reason {
            failure_reasons::TIMEOUT => &self.timeout,
            failure_reasons::TARGET_UNAVAILABLE => &self.target_unavailable,
            failure_reasons::FX_DENIED => &self.fx_denied,
            _ => &self.target_error,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> BTreeMap<String, u64> {
        [
            (failure_reasons::TIMEOUT, &self.timeout),
            (
                failure_reasons::TARGET_UNAVAILABLE,
                &self.target_unavailable,
            ),
            (failure_reasons::TARGET_ERROR, &self.target_error),
            (failure_reasons::FX_DENIED, &self.fx_denied),
        ]
        .into_iter()
        .map(|(reason, count)| (reason.to_string(), count.load(Ordering::Relaxed)))
        .filter(|(_, count)| *count > 0)
        .collect()
    }
}

/// One announcement of an observer to its function's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Announcement {
    /// The owner connection that was told.
    pub owner: Uuid,
    /// The revision of the message that told it; an ack echoing an older one
    /// is stale.
    pub revision: u64,
    /// Unique per announcement: the timeout of an earlier one, even at the
    /// same revision (an owner re-registering), does not count.
    pub generation: u64,
}

/// An activation accepted by policy, running or waiting for an in-flight
/// slot. The event is shared with every other observer it matched; the
/// target's argument is built from it when the activation starts, so a queued
/// activation costs a pointer, not a copy of the event.
pub(crate) struct PendingActivation {
    pub event: Arc<Completed>,
    pub(super) fx_activation_id: Option<String>,
    /// Set while it waits in a queue: the event is charged to the queues'
    /// budget until then.
    queued: Option<Arc<QueueBudget>>,
}

impl PendingActivation {
    pub(super) fn with_fx_activation_id(mut self, id: Option<String>) -> Self {
        self.fx_activation_id = id;
        self
    }

    /// One that starts now.
    pub(crate) fn running(event: Arc<Completed>) -> Self {
        Self {
            event,
            fx_activation_id: None,
            queued: None,
        }
    }

    /// One that waits in a queue, its event already charged to `budget`.
    pub(crate) fn queued(event: Arc<Completed>, budget: Arc<QueueBudget>) -> Self {
        Self {
            event,
            fx_activation_id: None,
            queued: Some(budget),
        }
    }
}

impl Drop for PendingActivation {
    /// Out of the queue (to run, or with the queue dropped): the queue's
    /// share of the budget goes back.
    fn drop(&mut self) {
        if let Some(budget) = self.queued.take() {
            budget.release(&self.event);
        }
    }
}

/// In-flight accounting: `running` activations hold a slot each; the rest
/// wait in `queue`, in engine arrival order.
#[derive(Default)]
pub(crate) struct Flow {
    pub running: u32,
    pub queue: VecDeque<PendingActivation>,
}

#[derive(Default)]
struct Timers {
    expiry: Option<tokio::task::AbortHandle>,
    /// `OWNER_TIMEOUT` for the current announcement.
    ack: Option<tokio::task::AbortHandle>,
}

/// One `iii.observe(source, target)`.
pub struct Observer {
    pub id: String,
    /// The observed function, `(namespace, function_id)`, shared with the
    /// function's other observers, its entry and its active set.
    pub function: Arc<FnKey>,
    /// The function each activation invokes, shared with the other
    /// observers that invoke it.
    pub target: Arc<FnKey>,
    /// The spec its observing worker asked for, kept only when it differs
    /// from what the observer's own fields give (a registration hook or a
    /// function prefix rewrote it): see [`Observer::spec_matches`].
    spec: Option<Box<ObserveSpec>>,
    /// `{}` when the observer has none.
    pub args: Value,
    pub filter: Filter,
    pub(crate) capture: CaptureSet,
    pub(crate) deliver: Deliver,
    /// The activation's metadata sidecar.
    pub metadata: Option<Value>,
    pub(crate) policy: Policy,
    pub created_at_ms: u64,
    /// Filter paths that could not be verified at creation.
    pub(crate) warnings: Vec<String>,
    /// The agent behind it, as its observing worker declared it. Part of its
    /// spec, so it never changes, whichever connection observes with it.
    pub(crate) agent: Option<ObserverAgent>,
    status: Lock<Status>,
    /// The id its observing worker gave it, when that worker took it over
    /// from the one it replaced (see [`ObserverRegistry::take_over`]). Set
    /// under the status lock.
    known_as: arc_swap::ArcSwapOption<String>,
    /// `status.state` is `active`: set with it, under the status lock, and
    /// read without the lock (the routed hook reads it on every activation).
    active: AtomicBool,
    pub(crate) fires: AtomicU64,
    /// Its counters, made when it first counts something (see
    /// [`Counters`]).
    counters: std::sync::OnceLock<Box<Counters>>,
    /// What it reads of a call's input, from its capture, deliver and
    /// filters, which never change.
    pub(crate) input_reads: InputReads,
    pub(crate) flow: Lock<Flow>,
    timers: Lock<Timers>,
    /// A timer was ever set in `timers`: until then, cancelling them takes
    /// no lock.
    timed: AtomicBool,
    /// Its place in its function's creation order, given when it joins the
    /// function's observers ([`ObserverRegistry::attach_to_function`]): `0`
    /// until then.
    seq: AtomicU64,
    /// It is one of its function's live observers: set as it joins them and
    /// cleared as it leaves, under the function's observers lock.
    member: AtomicBool,
    /// The function entry it joined (see [`Observer::joined_entry`]).
    joined: std::sync::OnceLock<std::sync::Weak<super::owner::FunctionEntry>>,
    /// Its function's active set in the routed view holds it: set and
    /// cleared with the set, under the registry's `rebuild` lock.
    in_active_set: AtomicBool,
    /// The engine created it for one of its own modules
    /// ([`super::ENGINE_CONNECTION`] observes it, for its whole life).
    engine_owned: bool,
}

crate::thread_safe::thread_safe!(Observer {
    id,
    function,
    target,
    spec,
    args,
    filter,
    capture,
    deliver,
    metadata,
    policy,
    created_at_ms,
    warnings,
    agent,
    status,
    active,
    fires,
    counters,
    input_reads,
    flow,
    timers,
    timed,
    seq,
    member,
    joined,
    in_active_set,
    engine_owned,
    known_as,
});

impl Drop for Observer {
    /// The drops the registry's export task has not sent to the metric yet.
    fn drop(&mut self) {
        super::dispatch::export_drops(self);
    }
}

/// Everything `Observer::new` needs; the registry builds it after validation.
pub(crate) struct NewObserver {
    pub id: String,
    pub function: Arc<FnKey>,
    pub target: Arc<FnKey>,
    /// The spec its observing worker asked for; `None` when the observer's
    /// own fields are its spec.
    pub spec: Option<ObserveSpec>,
    pub args: Value,
    pub filter: Filter,
    pub capture: CaptureSet,
    pub deliver: Deliver,
    pub metadata: Option<Value>,
    pub policy: Policy,
    pub warnings: Vec<String>,
    pub agent: Option<ObserverAgent>,
    pub observing: Observing,
    pub flags: Flags,
}

impl Observer {
    pub(crate) fn new(new: NewObserver) -> Self {
        let input_reads = InputReads::of(new.capture, &new.deliver, &new.filter);
        let engine_owned = new.observing.connection == super::ENGINE_CONNECTION;
        let spec = new.spec;
        let mut observer = Self {
            id: new.id,
            function: new.function,
            target: new.target,
            spec: None,
            args: new.args,
            filter: new.filter,
            capture: new.capture,
            deliver: new.deliver,
            metadata: new.metadata,
            policy: new.policy,
            created_at_ms: now_ms(),
            warnings: new.warnings,
            agent: new.agent,
            status: Lock::new(Status {
                flags: new.flags,
                fx_pending: None,
                state: ObserverState::Pending,
                why: Why::Nothing,
                observing: new.observing,
                untold: None,
                activations: 0,
            }),
            known_as: arc_swap::ArcSwapOption::empty(),
            active: AtomicBool::new(false),
            fires: AtomicU64::new(0),
            counters: std::sync::OnceLock::new(),
            input_reads,
            flow: Lock::new(Flow::default()),
            timers: Lock::new(Timers::default()),
            timed: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            member: AtomicBool::new(false),
            joined: std::sync::OnceLock::new(),
            in_active_set: AtomicBool::new(false),
            engine_owned,
        };
        if let Some(spec) = spec
            && !observer.has_spec(&spec)
        {
            observer.spec = Some(Box::new(spec));
        }
        {
            let status = observer.status.get_mut();
            let (state, why) = status.flags.state(status.fx_pending.is_some());
            if state == ObserverState::Active {
                status.flags.activated_once = true;
                *observer.active.get_mut() = true;
            }
            status.state = state;
            status.why = why;
        }
        observer
    }

    /// The id its observing worker knows it by: its own, unless that worker
    /// took it over (see [`ObserverRegistry::take_over`]). Everything the
    /// engine says of the observer has this id, but what it says to the
    /// function's host, which knows only the first.
    pub(crate) fn id_for_worker(&self) -> String {
        self.with_id_for_worker(str::to_string)
    }

    pub(crate) fn with_id_for_worker<R>(&self, read: impl FnOnce(&str) -> R) -> R {
        match &*self.known_as.load() {
            Some(id) => read(id),
            None => read(&self.id),
        }
    }

    /// The spec its observing worker asked for, when a registration hook or
    /// a function prefix rewrote it; `None` when its own fields give it.
    pub(crate) fn requested_spec(&self) -> Option<&ObserveSpec> {
        self.spec.as_deref()
    }

    /// Whether `spec` is the one this observer was created with: a replay
    /// with the same id must carry it (`OBSERVER_ID_CONFLICT` otherwise).
    pub(crate) fn spec_matches(&self, spec: &ObserveSpec) -> bool {
        match &self.spec {
            Some(own) => **own == *spec,
            None => self.has_spec(spec),
        }
    }

    /// Whether the observer's own fields give `spec`.
    fn has_spec(&self, spec: &ObserveSpec) -> bool {
        spec.function == *self.function
            && spec.target == *self.target
            && spec.args == self.args
            && self.filter.normalized_eq(&spec.filters)
            && spec.capture == self.capture
            && spec.deliver == self.deliver
            && spec.metadata == self.metadata
            && spec.max_fires == self.policy.max_fires
            && spec.expires_in_ms == self.policy.expires_in_ms
            && spec.max_in_flight == self.policy.max_in_flight
            && spec.agent == self.agent
    }

    /// Its state, `pending` until its `active` was told.
    pub fn state(&self) -> ObserverState {
        self.status.read().told()
    }

    pub fn reason(&self) -> Option<ErrorBody> {
        self.status.read().reason(self)
    }

    /// Whether its state reason's code is `code`, read without building the
    /// reason.
    pub(crate) fn reason_is(&self, code: &str) -> bool {
        self.status.read().reason_is(code)
    }

    /// Whether it is `active`, read without the status lock.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Whether a fire it has already counted runs: it is `active`, or it
    /// was disposed for reaching `max_fires`. That disposal keeps the queue,
    /// so every fire counted within `max_fires` runs, including one whose
    /// activation the last fire overtook. Any other state drops the fire.
    ///
    /// `active` is stored with the state, under the status lock, so an
    /// active observer answers without taking the lock: what each activation
    /// asks under its flow lock, its observer's queue full or not.
    pub(crate) fn runs_counted_fires(&self) -> bool {
        if self.is_active() {
            return true;
        }
        let status = self.status.read();
        match status.state {
            ObserverState::Active => true,
            ObserverState::Disposed => status
                .flags
                .disposed
                .as_deref()
                .is_some_and(|reason| reason.code == observe_codes::MAX_FIRES),
            _ => false,
        }
    }

    /// Whether it was disposed: set before its disposal takes it out of any
    /// index.
    pub(crate) fn is_disposed(&self) -> bool {
        self.status.read().flags.disposed.is_some()
    }

    /// Index and report creation under the same lock used by tier and endpoint
    /// changes. A concurrent change either sees the new observer or is picked
    /// up by the recheck after indexing. An observer that is `active` already
    /// is reported once it is in its active set (see [`Untold`]).
    pub(super) fn with_initial_state(
        self: &Arc<Self>,
        registry: &ObserverRegistry,
        connection: Uuid,
        index: impl FnOnce() -> bool,
    ) -> Option<Option<super::events::UnqueuedEvent>> {
        let mut status = self.status.write();
        if !index() {
            return None;
        }
        status.refresh_fx(registry, self);
        let (state, why) = status.flags.state(status.fx_pending.is_some());
        let active = state == ObserverState::Active;
        status.flags.activated_once = active;
        self.active.store(active, Ordering::Release);
        status.state = state;
        status.why = why;
        registry.state_counts.enter(&status.state);
        if active {
            status.hold_back(Some(connection));
            return Some(None);
        }
        Some(registry.tell_state(self, &status, Some(connection), true))
    }

    /// The change to `active` to tell once a refresh put the observer in its
    /// active set ([`ObserverRegistry::tell_joined`]): read before that
    /// refresh. `None` too while it is no member of its function, since a
    /// refresh leaves it out: whoever adds it reads this after.
    pub(super) fn untold(&self) -> Option<u32> {
        let untold = self.status.read().untold?;
        self.is_member().then_some(untold.activation)
    }

    /// State and reason read together.
    pub fn snapshot_state(&self) -> (ObserverState, Option<ErrorBody>) {
        let status = self.status.read();
        (status.told(), status.reason(self))
    }

    pub(crate) fn observing(&self) -> Observing {
        self.status.read().observing.clone()
    }

    /// The observing connection, read without copying the rest of
    /// [`Self::observing`].
    pub(crate) fn observing_connection(&self) -> Uuid {
        self.status.read().observing.connection
    }

    /// Its counters, to count with: made the first time.
    pub(crate) fn counters(&self) -> &Counters {
        self.counters.get_or_init(Box::default)
    }

    /// Its counters, when it counted anything: reading them makes none.
    pub(crate) fn counted(&self) -> Option<&Counters> {
        self.counters.get().map(|counters| &**counters)
    }

    /// What it dropped, by reason (see [`DropCounters::snapshot`]).
    pub(crate) fn drop_snapshot(&self) -> BTreeMap<String, u64> {
        self.counted()
            .map(|counters| counters.drops.snapshot())
            .unwrap_or_default()
    }

    /// Its activations that failed, by reason (see
    /// [`FailureCounters::snapshot`]).
    pub(crate) fn failure_snapshot(&self) -> BTreeMap<String, u64> {
        self.counted()
            .map(|counters| counters.failures.snapshot())
            .unwrap_or_default()
    }

    /// The worker name and namespace of its observing worker.
    pub(crate) fn observing_names(&self) -> (Option<Arc<str>>, Arc<str>) {
        let status = self.status.read();
        (
            status.observing.worker_name.clone(),
            status.observing.namespace.clone(),
        )
    }

    /// The `function_id` label of its metrics: its function's id. Made for
    /// the records that carry it, so an observer at rest holds no copy.
    pub(crate) fn function_label(&self) -> Arc<str> {
        Arc::from(self.function.1.as_str())
    }

    /// Whether the engine created this observer for one of its own modules.
    pub fn is_engine_owned(&self) -> bool {
        self.engine_owned
    }

    /// Its place in its function's creation order; `None` before it joined
    /// its function's observers.
    pub(crate) fn seq(&self) -> Option<u64> {
        match self.seq.load(Ordering::Acquire) {
            0 => None,
            seq => Some(seq),
        }
    }

    pub(crate) fn set_seq(&self, seq: u64) {
        self.seq.store(seq, Ordering::Release);
    }

    /// Whether it is one of its function's live observers.
    pub(crate) fn is_member(&self) -> bool {
        self.member.load(Ordering::Acquire)
    }

    pub(crate) fn set_member(&self, member: bool) {
        self.member.store(member, Ordering::Release);
    }

    /// The function entry it joined, while that entry is kept: the live one
    /// for its function as long as the observer is one of its members.
    pub(crate) fn joined_entry(&self) -> Option<Arc<super::owner::FunctionEntry>> {
        self.joined.get().and_then(std::sync::Weak::upgrade)
    }

    pub(crate) fn set_joined_entry(&self, entry: &Arc<super::owner::FunctionEntry>) {
        let _ = self.joined.set(Arc::downgrade(entry));
    }

    /// Whether its function's active set holds it (read under `rebuild`).
    pub(crate) fn in_active_set(&self) -> bool {
        self.in_active_set.load(Ordering::Acquire)
    }

    pub(crate) fn set_in_active_set(&self, held: bool) {
        self.in_active_set.store(held, Ordering::Release);
    }

    pub fn fires(&self) -> u64 {
        self.fires.load(Ordering::Relaxed)
    }

    pub(crate) fn set_observing(&self, observing: Observing) {
        self.status.write().observing = observing;
    }

    /// Names its observing worker, unless it left `connection` meanwhile (a
    /// hand-over, a `Reattach`).
    pub(crate) fn name_observing(
        &self,
        connection: Uuid,
        worker_name: Arc<str>,
        namespace: Arc<str>,
    ) {
        let mut status = self.status.write();
        if status.observing.connection == connection {
            status.observing.worker_name = Some(worker_name);
            status.observing.namespace = namespace;
        }
    }

    pub(crate) fn set_expiry_timer(&self, handle: tokio::task::AbortHandle) {
        let mut timers = self.timers.write();
        timers.expiry = Some(handle);
        self.timed.store(true, Ordering::Release);
    }

    pub(crate) fn set_ack_timer(&self, handle: tokio::task::AbortHandle) {
        let mut timers = self.timers.write();
        self.timed.store(true, Ordering::Release);
        if let Some(previous) = timers.ack.replace(handle) {
            previous.abort();
        }
    }

    pub(crate) fn cancel_ack_timer(&self) {
        if !self.timed.load(Ordering::Acquire) {
            return;
        }
        if let Some(handle) = self.timers.write().ack.take() {
            handle.abort();
        }
    }

    fn cancel_timers(&self) {
        if !self.timed.load(Ordering::Acquire) {
            return;
        }
        let mut timers = self.timers.write();
        for handle in [timers.expiry.take(), timers.ack.take()]
            .into_iter()
            .flatten()
        {
            handle.abort();
        }
    }

    pub(crate) fn is_expired(&self) -> bool {
        self.policy
            .expires_at
            .is_some_and(|expires_at| Instant::now() >= expires_at)
    }

    /// The flags, for decisions that depend on more than the state.
    #[cfg(test)]
    pub(crate) fn flags(&self) -> Flags {
        self.status.read().flags.clone()
    }

    /// Runs `f` with the flags, holding the status lock: for decisions that
    /// depend on more than the state, without copying them.
    pub(crate) fn with_flags<R>(&self, f: impl FnOnce(&Flags) -> R) -> R {
        f(&self.status.read().flags)
    }

    /// The announcement the observer waits for its owner to answer: told,
    /// and neither acked, failed nor disposed since. `None` otherwise.
    pub(crate) fn awaited_announcement(&self) -> Option<Announcement> {
        let status = self.status.read();
        let flags = &status.flags;
        flags
            .announced
            .filter(|_| flags.awaits_ack() && flags.failed.is_none() && flags.disposed.is_none())
    }

    /// Clears the owner announcement (no state depends on it) and returns
    /// it, with whether the owner had rejected the observer, whether it had
    /// acked it, and whether it failed for not acking it in time.
    pub(crate) fn take_announcement(&self) -> (Option<Announcement>, bool, bool, bool) {
        let mut status = self.status.write();
        let flags = &mut status.flags;
        let announced = flags.announced.take();
        let rejected = std::mem::take(&mut flags.rejected_by_owner);
        let timed_out = flags
            .failed
            .as_ref()
            .is_some_and(|error| error.code == observe_codes::OWNER_TIMEOUT);
        (announced, rejected, !flags.awaits_ack(), timed_out)
    }
}

/// Poisoning only means another thread panicked mid-update; the data is
/// still the best answer there is.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The lock an observer's status, and a function entry's parts, are kept
/// under: dashmap's `RwLock` (lock_api over parking_lot_core), the lock the
/// registry's maps take. While nobody else holds it, taking it is one
/// compare-exchange, with no allocation and no system call.
pub(crate) type Lock<T> = dashmap::RwLock<T>;

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Live observers by state, for the `iii.observers` gauge: counted on every
/// transition, and sent to the gauge every
/// [`DROP_EXPORT_INTERVAL`](super::dispatch::DROP_EXPORT_INTERVAL) with the
/// drop counts ([`ObserverRegistry::export_drops`]).
#[derive(Default)]
pub(crate) struct StateCounts {
    pending: AtomicI64,
    active: AtomicI64,
    suspended: AtomicI64,
    error: AtomicI64,
}

impl StateCounts {
    fn slot(&self, state: &ObserverState) -> Option<&AtomicI64> {
        match state {
            ObserverState::Pending => Some(&self.pending),
            ObserverState::Active => Some(&self.active),
            ObserverState::Suspended => Some(&self.suspended),
            ObserverState::Error => Some(&self.error),
            ObserverState::Disposed | ObserverState::Unknown(_) => None,
        }
    }

    pub fn enter(&self, state: &ObserverState) {
        if let Some(slot) = self.slot(state) {
            slot.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn leave(&self, state: &ObserverState) {
        if let Some(slot) = self.slot(state) {
            slot.fetch_sub(1, Ordering::Relaxed);
        }
    }

    pub fn get(&self, state: &ObserverState) -> i64 {
        self.slot(state)
            .map(|slot| slot.load(Ordering::Relaxed))
            .unwrap_or_default()
    }

    /// Sends each count to the `iii.observers` gauge.
    pub fn record(&self) {
        let Some(metrics) = super::metrics() else {
            return;
        };
        for (label, slot) in [
            ("pending", &self.pending),
            ("active", &self.active),
            ("suspended", &self.suspended),
            ("error", &self.error),
        ] {
            metrics.observers.record(
                slot.load(Ordering::Relaxed),
                &[opentelemetry::KeyValue::new("state", label)],
            );
        }
    }
}

/// A state change made under an observer's status lock
/// ([`ObserverRegistry::transition`]), for [`ObserverRegistry::settle`] once
/// the lock is released.
#[must_use = "a transition is settled once the status lock is released"]
pub(super) struct Transition {
    became: ObserverState,
    unqueued: Vec<super::events::UnqueuedEvent>,
    activeness_changed: bool,
}

/// What [`ObserverRegistry::settle_deferring_refresh`] leaves its caller.
#[must_use = "the active set follows, then a disposed observer is forgotten"]
pub(super) struct Settled {
    /// Activeness changed: the observer joins its function's active set or
    /// leaves it.
    pub refresh: bool,
    /// It was disposed: [`ObserverRegistry::forget`] drops it.
    pub disposed: bool,
    /// Told after the refresh ([`ObserverRegistry::tell_joined`]).
    pub untold: Option<u32>,
}

impl ObserverRegistry {
    /// Applies `change` to `observer`'s flags and re-derives its state. On a
    /// change, the observing worker hears about it (`observerstatechanged`),
    /// `engine::on-observers-changed` is called, the observer joins or leaves
    /// its function's active set when activeness changed, and a disposed
    /// observer is forgotten.
    pub(crate) fn update(&self, observer: &Arc<Observer>, change: impl FnOnce(&mut Flags)) {
        if let Some(transition) = self.transition(observer, change) {
            self.settle(observer, transition);
        }
    }

    pub(super) fn update_with_fx(&self, observer: &Arc<Observer>, change: impl FnOnce(&mut Flags)) {
        if let Some(transition) = self.transition_with_fx(observer, change) {
            self.settle(observer, transition);
        }
        if observer.with_flags(|flags| flags.was_withheld)
            && let Some(registry) = self.this()
        {
            registry.settle_withheld(observer);
        }
    }

    pub(super) fn transition_with_fx(
        &self,
        observer: &Arc<Observer>,
        change: impl FnOnce(&mut Flags),
    ) -> Option<Transition> {
        let mut status = observer.status.write();
        change(&mut status.flags);
        let fx_reason_changed = status.refresh_fx(self, observer);
        self.transition_locked(observer, &mut status, true, fx_reason_changed)
    }

    pub(crate) fn refresh_pending_fx(&self, connection: Uuid) {
        for observer in self.observing_for(connection) {
            self.refresh_pending_fx_observer(&observer, |status| {
                status.observing.connection == connection
            });
        }
    }

    /// Rechecks denied targets after their namespace's graph changes. A
    /// target can earn a new grade or effect set without being republished.
    pub(crate) fn refresh_pending_fx_in_namespace(&self, namespace: &str) {
        if !self
            .deps
            .get()
            .is_some_and(|deps| deps.workers.has_fx_scope() || deps.fx.has_policy())
        {
            return;
        }
        // The status lock precedes the target index when indexing. Take a
        // snapshot here so rechecks and settlement hold no index guards.
        let mut candidates = Vec::new();
        for entry in self
            .by_target
            .iter()
            .filter(|entry| entry.key().0 == namespace)
        {
            candidates.extend(entry.iter().map(|held| held.0.clone()));
        }
        for observer in candidates {
            self.refresh_pending_fx_observer(&observer, |status| status.why == Why::FxDenied);
        }
        for observer in self.naming_observers(namespace) {
            // Else it is one of the candidates above.
            if observer.target.0 != namespace {
                self.refresh_pending_fx_observer(&observer, |status| status.why == Why::FxDenied);
            }
        }
    }

    fn refresh_pending_fx_observer(
        &self,
        observer: &Arc<Observer>,
        should_refresh: impl FnOnce(&Status) -> bool,
    ) {
        let names = !self
            .named_functions(&observer.function, &observer.args)
            .is_empty();
        let transition = {
            let mut status = observer.status.write();
            let fx_reason_changed =
                if status.state == ObserverState::Pending && should_refresh(&status) {
                    status.refresh_fx(self, observer)
                } else if names {
                    status.refresh_named_fx(self, observer)
                } else {
                    return;
                };
            self.transition_locked(observer, &mut status, true, fx_reason_changed)
        };
        if let Some(transition) = transition {
            self.settle(observer, transition);
        }
        if names && let Some(registry) = self.this() {
            registry.settle_withheld(observer);
            if observer.with_flags(|flags| flags.returning && flags.was_withheld) {
                registry.announce_returned(std::slice::from_ref(observer));
            }
        }
    }

    /// The part of [`Self::update`] done under `observer`'s status lock:
    /// applies `change`, re-derives the state and, on a change, tells the
    /// observing worker (`observerstatechanged`) and hands
    /// `engine::on-observers-changed` its call, so one observer's transitions
    /// reach both in the order they happened. `None` when the state and its
    /// reason stayed the same. The caller settles a transition
    /// ([`Self::settle`]), which tells a change to `active`.
    pub(super) fn transition(
        &self,
        observer: &Arc<Observer>,
        change: impl FnOnce(&mut Flags),
    ) -> Option<Transition> {
        let mut status = observer.status.write();
        change(&mut status.flags);
        self.transition_locked(observer, &mut status, true, false)
    }

    /// Derives and reports the transition after the caller updates the flags
    /// and, when rechecking policy, refreshes the FX reason. The caller holds
    /// the status lock. The observing worker is told only when `tell`.
    fn transition_locked(
        &self,
        observer: &Arc<Observer>,
        status: &mut Status,
        tell: bool,
        fx_reason_changed: bool,
    ) -> Option<Transition> {
        let (state, why) = status.flags.state(status.fx_pending.is_some());
        let state_changed = state != status.state;
        let reason_changed = why != status.why || (why == Why::FxDenied && fx_reason_changed);
        if !state_changed && !reason_changed {
            return None;
        }
        let was_active = status.state == ObserverState::Active;
        let mut unqueued = Vec::new();
        // Created `active`, with nobody told: a `pending` that comes first is
        // the answer to its `observe`.
        let answers = match state {
            ObserverState::Pending if tell => status.untold.take_if(|u| u.answers.is_some()),
            _ => None,
        }
        .and_then(|untold| untold.answers);
        if answers.is_some() {
            status.flags.activated_once = false;
        }
        unqueued.extend(self.tell_active(observer, status, tell));
        if state_changed {
            self.state_counts.leave(&status.state);
            self.state_counts.enter(&state);
            if state == ObserverState::Active {
                status.flags.activated_once = true;
            }
            observer
                .active
                .store(state == ObserverState::Active, Ordering::Release);
        }
        status.state = state.clone();
        status.why = why;
        if state == ObserverState::Active {
            status.hold_back(None);
        } else {
            unqueued.extend(self.tell_state(observer, status, answers, tell));
        }
        Some(Transition {
            activeness_changed: was_active != (state == ObserverState::Active),
            became: state,
            unqueued,
        })
    }

    /// Tells `observer`'s state: with `tell` its observing worker, as the
    /// answer to the `observe` that `answers` sent (`observeresult`) or as a
    /// change (`observerstatechanged`), and `engine::on-observers-changed`.
    /// Under its status lock.
    fn tell_state(
        &self,
        observer: &Arc<Observer>,
        status: &Status,
        answers: Option<Uuid>,
        tell: bool,
    ) -> Option<super::events::UnqueuedEvent> {
        // The engine hears nothing about the observers it owns.
        if tell && !observer.is_engine_owned() {
            let (id, state) = (observer.id_for_worker(), status.state.clone());
            let (connection, message) = match answers {
                Some(connection) => (
                    connection,
                    Message::ObserveResult {
                        id,
                        state,
                        error: None,
                        warnings: observer.warnings.clone(),
                    },
                ),
                None => (
                    status.observing.connection,
                    Message::ObserverStateChanged {
                        id,
                        state,
                        reason: status.reason(observer),
                        fires: observer.fires(),
                    },
                ),
            };
            self.notify(connection, message);
        }
        self.observer_changed(observer, &status.state, &|| status.reason(observer))
    }

    /// Tells the `active` that waits, if one does, its observing worker too
    /// with `tell`. Under `observer`'s status lock, its state still `active`.
    fn tell_active(
        &self,
        observer: &Arc<Observer>,
        status: &mut Status,
        tell: bool,
    ) -> Option<super::events::UnqueuedEvent> {
        let answers = status.untold.take()?.answers;
        self.tell_state(observer, status, answers, tell)
    }

    /// Tells the change to `active` that `untold` numbers
    /// ([`Observer::untold`]), unless a later change told it. A refresh of
    /// the active set comes between the two: `observer` is in the set now.
    pub(super) fn tell_joined(&self, observer: &Arc<Observer>, untold: Option<u32>) {
        let Some(activation) = untold else {
            return;
        };
        let unqueued = {
            let mut status = observer.status.write();
            if status.untold.map(|untold| untold.activation) != Some(activation) {
                return;
            }
            self.tell_active(observer, &mut status, true)
        };
        if let Some(event) = unqueued {
            event.evaluate();
        }
    }

    /// The part of [`Self::update`] done once `observer`'s status lock is
    /// released: the `engine::on-observers-changed` call no evaluator took is
    /// evaluated, an observer in `disposed` or `error` leaves its owner's set
    /// (`observerremoved`), the observer joins or leaves its function's
    /// active set when activeness changed, then a change to `active` is told,
    /// and a disposed observer is forgotten.
    pub(super) fn settle(&self, observer: &Arc<Observer>, transition: Transition) {
        let releases_returning = matches!(
            &transition.became,
            ObserverState::Disposed | ObserverState::Error
        ) && observer.with_flags(|flags| flags.returning);
        let settled = self.settle_deferring_refresh(observer, transition);
        if settled.refresh {
            self.refresh_observer(observer);
            self.tell_joined(observer, settled.untold);
        }
        if settled.disposed {
            self.forget(observer);
        }
        if releases_returning && let Some(registry) = self.this() {
            registry.announce_returned(std::slice::from_ref(observer));
        }
    }

    /// [`Self::settle`] but for the change of its function's active set and
    /// the disposed observer's forgetting, which the caller does, in that
    /// order: put the observer in its active set or take it out when
    /// activeness changed ([`Self::refresh_observers`] does many at once),
    /// tell a change to `active` ([`Self::tell_joined`]), then forget it if it
    /// was disposed.
    pub(super) fn settle_deferring_refresh(
        &self,
        observer: &Arc<Observer>,
        transition: Transition,
    ) -> Settled {
        let Transition {
            became,
            unqueued,
            activeness_changed,
        } = transition;
        tracing::debug!(observer_id = %observer.id, state = %became, "observer state changed");
        for event in unqueued {
            event.evaluate();
        }

        if became == ObserverState::Disposed || became == ObserverState::Error {
            // Out of the owner's set: it hears `observerremoved`.
            self.withdraw_from_owner(observer);
            if !observer.reason_is(observe_codes::MAX_FIRES) {
                let dropped = std::mem::take(&mut observer.flow.write().queue).len() as u64;
                if dropped > 0 {
                    observer
                        .counters()
                        .drops
                        .inactive
                        .fetch_add(dropped, Ordering::Relaxed);
                }
            }
        }
        if became != ObserverState::Active {
            // A reporting connection waiting for room in this observer's
            // queue reads on: its events no longer reach the queue.
            self.queue_budget.room.notify_waiters();
        }
        Settled {
            refresh: activeness_changed,
            disposed: became == ObserverState::Disposed,
            untold: match became {
                ObserverState::Active => observer.untold(),
                _ => None,
            },
        }
    }

    /// Disposes `observer` with `code` as the state reason.
    pub(crate) fn dispose(&self, observer: &Arc<Observer>, code: &str, message: impl Into<String>) {
        let reason = Arc::new(ErrorBody::new(code, message));
        self.update(observer, |flags| {
            if flags.disposed.is_none() {
                flags.disposed = Some(reason);
            }
        });
    }

    /// Disposes `observer` at the request of whoever observes with it (its
    /// observing worker, or the engine for its own): as [`Self::dispose`],
    /// with no tombstone, since that observer replays no handle it disposed.
    /// The reason is shared by every such disposal.
    pub(crate) fn dispose_unobserved(&self, observer: &Arc<Observer>) {
        static BY_WORKER: std::sync::OnceLock<Arc<ErrorBody>> = std::sync::OnceLock::new();
        static BY_ENGINE: std::sync::OnceLock<Arc<ErrorBody>> = std::sync::OnceLock::new();
        let (reason, message) = if observer.is_engine_owned() {
            (&BY_ENGINE, "disposed by the engine")
        } else {
            (&BY_WORKER, "disposed by its observing worker")
        };
        let reason = reason
            .get_or_init(|| Arc::new(ErrorBody::new(observe_codes::UNOBSERVED, message)))
            .clone();
        self.update(observer, |flags| {
            if flags.disposed.is_none() {
                flags.disposed = Some(reason);
                flags.tombstone = false;
            }
        });
    }

    /// Answers the replayed `observe` of `observer` from `connection`, its
    /// observing connection, deciding and answering under its status lock, so no
    /// transition comes between the two. An observer in `error` is refused
    /// with that error, its handle's last answer (decision 56): it is
    /// disposed as it answers, so the worker holds nothing under the id any
    /// more, and neither does the engine. Nothing more is sent about it, and
    /// no tombstone is left; the caller sends the refusal, the `Err`. Any
    /// other observer is answered with its current state (a `disposed` one
    /// with why), and from then on that connection hears its disposal in
    /// order (see [`Observing::answered`]).
    pub(crate) fn answer_replay(
        &self,
        observer: &Arc<Observer>,
        connection: Uuid,
    ) -> Result<(), ErrorBody> {
        static REFUSED: std::sync::OnceLock<Arc<ErrorBody>> = std::sync::OnceLock::new();
        let mut status = observer.status.write();
        if status.flags.disposed.is_none()
            && let Some(failed) = status.flags.failed.clone()
        {
            status.flags.disposed = Some(
                REFUSED
                    .get_or_init(|| {
                        Arc::new(ErrorBody::new(
                            observe_codes::UNOBSERVED,
                            "its replayed observe was refused with its error",
                        ))
                    })
                    .clone(),
            );
            status.flags.tombstone = false;
            let transition = self.transition_locked(observer, &mut status, false, false);
            drop(status);
            if let Some(transition) = transition {
                self.settle(observer, transition);
            }
            return Err(ErrorBody::clone(&failed));
        }
        status.observing.answered = true;
        let state = status.told();
        // Its creation is answered first, both before the `active` that waits.
        let created = status.untold.as_mut().and_then(|u| u.answers.take());
        let error = (state == ObserverState::Disposed)
            .then(|| status.reason(observer))
            .flatten();
        for connection in created.into_iter().chain([connection]) {
            self.notify(
                connection,
                Message::ObserveResult {
                    id: observer.id_for_worker(),
                    state: state.clone(),
                    error: error.clone(),
                    warnings: observer.warnings.clone(),
                },
            );
        }
        Ok(())
    }

    /// Suspends `observer`, whose observing worker `connection` is gone and
    /// is not told: it learns its observers' states again when it reattaches
    /// or replays them. Nothing when another connection observes with it by
    /// now ([`Self::take_over`]).
    pub(super) fn suspend(&self, observer: &Arc<Observer>, connection: Uuid) -> Option<Transition> {
        let mut status = observer.status.write();
        if status.observing.connection != connection {
            return None;
        }
        status.flags.observing_connected = false;
        self.transition_locked(observer, &mut status, false, false)
    }

    /// Gives `observer`, which `previous` observes with, to the connection of
    /// `observing`, answered there under `id` with its current state. It is
    /// the same observer: its function's host hears nothing, and its queue,
    /// its in-flight calls and its counters stay. `false` when `previous`
    /// has it no more, or it is in `error`.
    pub(super) fn take_over(
        &self,
        observer: &Arc<Observer>,
        previous: Uuid,
        id: &str,
        observing: Observing,
    ) -> bool {
        let mut status = observer.status.write();
        let flags = &status.flags;
        if status.observing.connection != previous
            || !flags.observing_connected
            || flags.failed.is_some()
            || flags.disposed.is_some()
        {
            return false;
        }
        let state = status.told();
        // Its creation is answered first, where and under the id it was asked for.
        if let Some(created) = status.untold.as_mut().and_then(|u| u.answers.take()) {
            self.notify(
                created,
                Message::ObserveResult {
                    id: observer.id_for_worker(),
                    state: state.clone(),
                    error: None,
                    warnings: observer.warnings.clone(),
                },
            );
        }
        let connection = observing.connection;
        status.observing = Observing {
            answered: true,
            ..observing
        };
        let known_as = (id != observer.id).then(|| Arc::new(id.to_string()));
        // The new id before the old one goes: it is always found.
        if known_as.is_some() {
            self.known_as
                .insert(Arc::from(id), Arc::from(observer.id.as_str()));
        }
        if let Some(left) = observer.known_as.swap(known_as)
            && *left != id
        {
            self.known_as.remove(left.as_str());
        }
        // Under the status lock, as [`Self::index`] is called.
        let held = Held(observer.clone());
        self.by_connection
            .entry(connection)
            .or_default()
            .insert(held.clone());
        self.by_connection.remove_if_mut(&previous, |_, observing| {
            observing.remove(&held);
            observing.is_empty()
        });
        self.notify(
            connection,
            Message::ObserveResult {
                id: id.to_string(),
                state,
                error: None,
                warnings: observer.warnings.clone(),
            },
        );
        drop(status);
        // The limits of the new connection decide from here.
        self.refresh_pending_fx_observer(observer, |_| true);
        true
    }

    /// Moves `observer` to `error`: a rejection that arrived after creation.
    pub(crate) fn fail(&self, observer: &Arc<Observer>, error: ErrorBody) {
        self.update(observer, |flags| {
            if flags.failed.is_none() {
                flags.failed = Some(Arc::new(error));
            }
        });
    }

    /// Files `observer`, just given its id in `by_id`, under `connection` and
    /// under its target. Called under its status lock (see
    /// [`Self::publish`]): its disposal, which takes that lock first, always
    /// finds both entries to take out.
    pub(super) fn index(&self, observer: &Arc<Observer>, connection: Uuid) {
        let held = Held(observer.clone());
        self.by_connection
            .entry(connection)
            .or_default()
            .insert(held.clone());
        match self.by_target.get_mut(&observer.target) {
            Some(mut targeting) => {
                targeting.insert(held);
            }
            None => {
                self.by_target
                    .entry(observer.target.clone())
                    .or_default()
                    .insert(held);
            }
        }
    }

    /// Takes `observer`'s entries out of the connection and target indexes:
    /// its own, not those of another observer under the same id.
    fn unindex(&self, observer: &Arc<Observer>, connection: Uuid) {
        let held = Held(observer.clone());
        self.by_connection
            .remove_if_mut(&connection, |_, observing| {
                observing.remove(&held);
                observing.is_empty()
            });
        self.by_target
            .remove_if_mut(&observer.target, |_, targeting| {
                targeting.remove(&held);
                targeting.is_empty()
            });
    }

    /// Drops every index entry of a disposed observer. Its observing worker
    /// replaying it later learns why it is gone from its tombstone, unless
    /// that worker disposed of it, or the engine owns it (the engine replays
    /// nothing). A connected worker that had the observer's answer hears the
    /// disposal itself, so the tombstone answers no `observe` of its own on
    /// that connection: the id is free for it at once (decision 56).
    pub(super) fn forget(&self, observer: &Arc<Observer>) {
        observer.cancel_timers();
        self.by_id.remove_if(observer.id.as_str(), |current, _| {
            Arc::ptr_eq(&current.0, observer)
        });
        let (id, connection, connected, answered, tombstone, reason) = {
            let status = observer.status.read();
            (
                observer.id_for_worker(),
                status.observing.connection,
                status.flags.observing_connected,
                status.observing.answered,
                status.flags.tombstone,
                status.flags.disposed.clone(),
            )
        };
        self.known_as
            .remove_if(id.as_str(), |_, own| **own == *observer.id);
        if tombstone && !observer.is_engine_owned() {
            let id: Arc<str> = Arc::from(id);
            let until = Instant::now()
                + std::time::Duration::from_millis(self.config.load().observer_grace_ms);
            self.remember_tombstone(
                id.clone(),
                Tombstone {
                    connection,
                    reason: reason.unwrap_or_else(|| {
                        Arc::new(ErrorBody::new(
                            observe_codes::UNOBSERVED,
                            "the observer was disposed",
                        ))
                    }),
                    until,
                    heard: answered && connected,
                },
            );
            // Before the observer leaves the connection's index: a close
            // that finds it gone from there finds its tombstone here.
            if connected {
                self.note_tombstones(connection, [(until, id)]);
            }
        }
        self.unindex(observer, connection);
        self.detach_from_function(observer);
    }

    /// Keeps `tombstone` for its grace period. Tombstones expire in the order
    /// they were made, so the oldest are dropped first, as they expire or
    /// when there are more than [`MAX_TOMBSTONES`]: amortized constant work
    /// per disposal, however many observers churn. One that expired and was
    /// not dropped yet is ignored where it is read.
    pub(super) fn remember_tombstone(&self, id: Arc<str>, tombstone: Tombstone) {
        let until = tombstone.until;
        self.tombstones.insert(id.clone(), tombstone);
        let mut order = lock(&self.tombstone_order);
        order.push_back((until, id));
        let now = Instant::now();
        while let Some((oldest, _)) = order.front() {
            if *oldest > now && self.tombstones.len() <= MAX_TOMBSTONES {
                break;
            }
            let Some((oldest, id)) = order.pop_front() else {
                break;
            };
            // A newer tombstone for the same id stays.
            self.tombstones
                .remove_if(&id, |_, current| current.until == oldest);
        }
    }

    /// Files tombstones that `connection`, a connected worker's, holds (see
    /// `tombstoned`), each with its expiry, so its close finds them without
    /// a scan of every tombstone. Expired ones are dropped from the front,
    /// and the oldest past [`MAX_TOMBSTONES`]: amortized constant work per
    /// tombstone.
    pub(super) fn note_tombstones(
        &self,
        connection: Uuid,
        tombstones: impl IntoIterator<Item = (Instant, Arc<str>)>,
    ) {
        let mut tombstones = tombstones.into_iter().peekable();
        if tombstones.peek().is_none() {
            return;
        }
        let now = Instant::now();
        let mut held = self.tombstoned.entry(connection).or_default();
        held.extend(tombstones);
        while held.front().is_some_and(|(until, _)| *until <= now) || held.len() > MAX_TOMBSTONES {
            held.pop_front();
        }
    }

    /// Keeps what `connection`'s observers became when its grace period
    /// ended (see [`Expired`]), for `observers.disposed_retention_ms`. Like
    /// tombstones, records expire oldest first, and the oldest are dropped
    /// early when they hold more than [`MAX_EXPIRED_OBSERVERS`] observers.
    pub(crate) fn remember_expired(
        &self,
        connection: Uuid,
        token: Uuid,
        disposed: Vec<(Arc<str>, Arc<ErrorBody>)>,
    ) {
        let retention = std::time::Duration::from_millis(self.config().disposed_retention_ms);
        if disposed.is_empty() || retention.is_zero() {
            return;
        }
        let now = Instant::now();
        let until = now + retention;
        let count = disposed.len();
        self.expired.insert(
            connection,
            Expired {
                token,
                disposed,
                until,
            },
        );
        let mut order = lock(&self.expired_order);
        order.queue.push_back((until, connection, count));
        order.held += count;
        while let Some((oldest, _, _)) = order.queue.front() {
            if *oldest > now && order.held <= MAX_EXPIRED_OBSERVERS {
                break;
            }
            let Some((oldest, connection, count)) = order.queue.pop_front() else {
                break;
            };
            order.held -= count;
            self.expired
                .remove_if(&connection, |_, current| current.until == oldest);
        }
    }

    /// Sends `msg` to `connection`, after everything sent to it before. It
    /// goes straight into the connection's channel while that has room and
    /// nothing waits before it; otherwise it waits in the connection's
    /// backlog, which one task per connection sends while it holds anything,
    /// so a slow worker never holds up another's notifications. A connection
    /// that is gone drops the message.
    ///
    /// The backlog is bounded ([`NOTIFY_QUEUE`]): a worker that stops reading
    /// while its notifications pile up is disconnected, so it reconnects and
    /// resyncs (replayed observers, a fresh `functionregistered`) instead of
    /// the engine holding an ever-growing backlog for it.
    pub(crate) fn notify(&self, connection: Uuid, msg: Message) {
        let existing = self.notifiers.get(&connection).map(|n| Arc::clone(&n));
        let notifier = match existing {
            Some(notifier) => notifier,
            None => {
                let Some(deps) = self.deps.get() else {
                    return;
                };
                let Some(worker) = deps.workers.get_worker(&connection) else {
                    return;
                };
                // A connection in teardown gets no new notifier: it would
                // outlive the connection in `notifiers`.
                if worker
                    .cleanup_claimed
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return;
                }
                let notifier = self.notifiers.entry(connection).or_insert_with(|| {
                    Arc::new(Notifier {
                        channel: worker.channel.clone(),
                        evict: worker.evict.clone(),
                        backlog: Lock::new(Backlog::default()),
                    })
                });
                Arc::clone(&notifier)
            }
        };
        let mut backlog = notifier.backlog.write();
        if backlog.closed {
            drop(backlog);
            self.notifiers.remove(&connection);
            return;
        }
        if !backlog.sending {
            let msg = match notifier.channel.try_send(Outbound::Protocol(msg)) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    drop(backlog);
                    self.notifiers.remove(&connection);
                    return;
                }
                Err(mpsc::error::TrySendError::Full(msg)) => msg,
            };
            let Some(runtime) = self.runtime() else {
                return;
            };
            backlog.queue.push_back(msg);
            backlog.sending = true;
            drop(backlog);
            runtime.spawn(send_backlog(notifier));
            return;
        }
        if backlog.queue.len() >= NOTIFY_QUEUE {
            drop(backlog);
            tracing::warn!(
                connection = %connection,
                queued = NOTIFY_QUEUE,
                "a worker is not reading its observe notifications; closing its connection \
                 so it reconnects and resyncs"
            );
            self.notifiers.remove(&connection);
            notifier.evict.notify_one();
            return;
        }
        backlog.queue.push_back(Outbound::Protocol(msg));
    }
}

/// Sends `notifier`'s backlog, oldest first, until it is empty or the
/// connection's channel closes.
async fn send_backlog(notifier: Arc<Notifier>) {
    loop {
        let msg = {
            let mut backlog = notifier.backlog.write();
            match backlog.queue.pop_front() {
                Some(msg) => msg,
                None => {
                    backlog.sending = false;
                    return;
                }
            }
        };
        if notifier.channel.send(msg).await.is_err() {
            let mut backlog = notifier.backlog.write();
            backlog.closed = true;
            backlog.queue.clear();
            return;
        }
    }
}

/// Observe notifications waiting for one connection before the engine
/// disconnects it.
pub(crate) const NOTIFY_QUEUE: usize = 4096;

/// One connection's notifications: its channel, and what waits for room in it.
pub(crate) struct Notifier {
    channel: mpsc::Sender<Outbound>,
    evict: Arc<tokio::sync::Notify>,
    backlog: Lock<Backlog>,
}

/// Notifications waiting for room in a connection's channel, oldest first.
#[derive(Default)]
struct Backlog {
    queue: VecDeque<Outbound>,
    /// A task is sending `queue`: a new notification waits behind it.
    sending: bool,
    /// The connection's channel closed while that task sent.
    closed: bool,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dashmap::DashMap;

    use super::*;
    use crate::{
        function::FunctionsRegistry,
        invocation::InvocationHandler,
        worker_connections::{WorkerConnection, WorkerConnectionRegistry},
    };

    /// A worker that stops reading its notifications is disconnected once its
    /// queue is full, instead of the engine buffering for it without bound.
    #[tokio::test]
    async fn a_worker_that_stops_reading_its_notifications_is_evicted() {
        let registry = Arc::new(ObserverRegistry::new());
        let workers = Arc::new(WorkerConnectionRegistry::new());
        let (tx, _never_drained) = mpsc::channel(1);
        let worker = WorkerConnection::new(tx);
        let (id, evict) = (worker.id, worker.evict.clone());
        workers.register_worker(worker);
        let invocations = Arc::new(InvocationHandler::new());
        registry.attach(
            Arc::new(FunctionsRegistry::new()),
            workers,
            Arc::downgrade(&invocations),
            Arc::new(DashMap::new()),
            Arc::default(),
            Arc::default(),
        );

        // The first fills the connection's channel; the rest wait in its
        // backlog, and the one past it closes the connection.
        for revision in 0..=NOTIFY_QUEUE as u64 + 1 {
            registry.notify(
                id,
                Message::ObserverRemoved {
                    function_id: "orders::create".into(),
                    namespace: "default".into(),
                    revision,
                    id: "obs".into(),
                },
            );
        }
        tokio::time::timeout(Duration::from_secs(5), evict.notified())
            .await
            .expect("the connection is evicted");
        assert!(
            registry.notifiers.get(&id).is_none(),
            "its backlog is dropped"
        );
    }

    #[test]
    fn the_default_capture_set_is_the_default_capture() {
        assert_eq!(
            CaptureSet::from_list(&crate::protocol::default_capture()),
            CaptureSet::DEFAULT
        );
        // Decision 62: `[input, output, caller]`, no `metadata`.
        assert_eq!(
            CaptureSet::DEFAULT.to_list(),
            vec![Capture::Input, Capture::Output, Capture::Caller]
        );
    }

    /// `input` / `output` fire on success, `error` on error; `caller` and
    /// `metadata` fire on nothing; `[]` fires on success; a non-empty
    /// capture that fires on nothing is refused.
    #[test]
    fn capture_decides_the_outcomes_that_fire() {
        use Capture::{Caller, Error, Input, Metadata, Output};
        for (list, on_success, on_error) in [
            (crate::protocol::default_capture(), true, false),
            (vec![Input], true, false),
            (vec![Output, Caller], true, false),
            (vec![Input, Metadata], true, false),
            (vec![Error, Caller], false, true),
            (vec![Error, Metadata], false, true),
            (vec![Error, Input], true, true),
            (vec![Output, Error], true, true),
            (vec![], true, false),
        ] {
            let set = CaptureSet::resolve(&list).expect("passes the gate");
            assert_eq!(
                (set.fires(true), set.fires(false)),
                (on_success, on_error),
                "{list:?}"
            );
        }
        for list in [vec![Caller], vec![Metadata], vec![Caller, Metadata]] {
            assert!(CaptureSet::resolve(&list).is_err(), "{list:?}");
        }
        assert_eq!(CaptureSet::from_list(&[]).to_list(), Vec::<Capture>::new());
    }
    /// The metric is told each drop once: what was counted since the last
    /// export, nothing when there was none.
    #[test]
    fn drops_are_exported_once() {
        let drops = DropCounters::default();
        drops.overflow.fetch_add(3, Ordering::Relaxed);
        drops.inactive.fetch_add(1, Ordering::Relaxed);
        let mut first: Vec<_> = drops.unexported().collect();
        first.sort();
        assert_eq!(
            first,
            [(observe_codes::INACTIVE, 1), (observe_codes::OVERFLOW, 3)]
        );
        assert_eq!(drops.unexported().count(), 0);
        drops.overflow.fetch_add(2, Ordering::Relaxed);
        assert_eq!(
            drops.unexported().collect::<Vec<_>>(),
            [(observe_codes::OVERFLOW, 2)]
        );
        assert_eq!(drops.snapshot().get("OVERFLOW"), Some(&5));
    }
}
