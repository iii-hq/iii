// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx: trusted evidence that a worker runs sealed.
//!
//! Compose binds a sealed run through the control functions
//! (`engine::fx::seal::{arm,ready,events,revoke}`), which need the control secret of
//! the managed engine's bootstrap. The guest connects to the private sealed listener
//! with its run token as `Authorization: Bearer`; the token binds the connection to
//! the run, with the operator's fx installed before its first frame. Nothing the
//! guest sends creates, extends or ends a binding.
//!
//! ```text
//!  Compose ── stdin bootstrap {control, sealed_listener} ──► engine
//!  Compose ── arm {token_hash, fx, generation, package} ──►  binding Armed
//!  guest   ── sealed listener, Bearer <run token> ───────►  connection bound, armed fx
//!  Compose ── ready {receipt} ───────────────────────────►  binding Live (lease 10 s)
//!  Compose ── events {after, page} every 2 s ────────────►  lease renewed, or Invalid
//!  Compose ── revoke {reason} ───────────────────────────►  Revoked or Invalid
//! ```
//!
//! The live state is in memory only: a lost control connection, a lease
//! expiry, a gap or an engine restart ends it, and only a continuous page
//! brings it back.

mod binding;
pub(crate) mod breach;
#[cfg(test)]
mod breach_tests;
pub(crate) mod check;
#[cfg(test)]
mod check_tests;
pub(crate) mod denials;
pub mod listener;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use dashmap::try_result::TryResult;
use iii_fx_policy::EarnedGrade;
use iii_sandbox_contract::{
    ADAPTER_INFO_SUFFIX, ContentDigest, ControlSecret, FX_BREACH_NOT_PERSISTED, FX_SEAL_FORBIDDEN,
    FX_SEAL_GAP, FX_SEAL_INVALID, FX_SEAL_UNAVAILABLE, FX_SEAL_UNBOUND, SEAL_ARM_DEADLINE_MS,
    SealArmRequest, SealBoundary, SealControlResponse, SealEventsRequest, SealId, SealReadyRequest,
    SealRevokeRequest, SealRun, SealState, TokenHash, WorkerSealEventsResponse,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;

use self::binding::{Arming, Binding, Outcome};
use self::breach::PageBreach;
use crate::engine::Engine;
use crate::fx::WorkerFx;
use crate::observer::events::CONFIGURATION_ON_UPDATED;
use crate::protocol::{DEFAULT_NAMESPACE, ErrorBody};

const ARM_DEADLINE: Duration = Duration::from_millis(SEAL_ARM_DEADLINE_MS);
/// Longer than any check: its engine ends first.
const CHECK_ARMED: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// The prefix of the Compose daemon's functions. A sealed connection never reaches them.
const COMPOSE_PREFIX: &str = "compose::";

/// Whether a sealed guest may register `function_id`: not an id of the operator plane
/// (`compose::*`, `sandbox::*`, or an adapter's `<name>::adapter::*` and `<name>::worker::*`).
pub(crate) fn sealed_may_register(function_id: &str) -> bool {
    if function_id.starts_with(COMPOSE_PREFIX)
        || function_id.starts_with(iii_sandbox_contract::PUBLIC_PREFIX)
    {
        return false;
    }
    !function_id
        .split_once("::")
        .is_some_and(|(_, rest)| rest.starts_with("adapter::") || rest.starts_with("worker::"))
}

// The functions in `default` that a sealed connection may call (see
// `Engine::sealed_allows`), the configuration calls of its own entry only, and the calls about
// its own functions only: one list each in the contract crate, which `fx::check` reads too. The
// own entry is opened apart, per call (`SealBond::calls_own_configuration`) and per observer
// (`Engine::sealed_observes_own_configuration`), and the own functions per call
// (`Engine::sealed_calls_about_own_function`).
pub(crate) use iii_sandbox_contract::SEALED_ENGINE_FUNCTIONS;
use iii_sandbox_contract::SEALED_OWN_CONFIGURATION_CALLS as OWN_CONFIGURATION_CALLS;
use iii_sandbox_contract::SEALED_OWN_FUNCTION_CALLS as OWN_FUNCTION_CALLS;
const CONFIGURATION_ENSURE: &str = "configuration::ensure";
const CONFIGURATION_REGISTER: &str = "configuration::register";
const CONFIGURATION_SET: &str = "configuration::set";

/// What a bound connection carries: the run it belongs to and the operator's fx.
#[derive(Debug, PartialEq)]
pub struct SealBond {
    pub namespace: String,
    pub worker: String,
    pub seal_id: SealId,
    /// The fx of `arm`. Its ceiling caps the connection; its effect sets replace the guest's.
    pub fx: Option<WorkerFx>,
    /// The one configuration entry the connection may reach (`III_CONFIG_NAME`).
    pub config_name: Option<String>,
    /// The references of the operator's `config_override`: the only ones a read of the entry
    /// by the connection expands. Empty: none expands.
    pub config_references: std::collections::HashSet<iii_sandbox_contract::ConfigReference>,
    /// A worker of a run of `fx::check` ([`check`]), not a sealed run.
    pub check: bool,
    /// The operator's `config_override`, which each answer to the connection holds.
    pub config_override: Option<iii_sandbox_contract::ConfigOverride>,
}

impl SealBond {
    /// Whether calling `function_id` with `data` reaches only the run's own configuration
    /// entry: `configuration::get`, `configuration::ensure` or `configuration::set` in `default`
    /// with `id` = `III_CONFIG_NAME`. Only a call checks this; a trigger or a listing never
    /// opens them.
    pub(crate) fn calls_own_configuration(
        &self,
        namespace: Option<&str>,
        function_id: &str,
        data: &Value,
    ) -> bool {
        let opened = OWN_CONFIGURATION_CALLS.contains(&function_id)
            || self.check
                && iii_sandbox_contract::CHECK_OWN_CONFIGURATION_CALLS.contains(&function_id);
        opened
            && namespace.unwrap_or(DEFAULT_NAMESPACE) == DEFAULT_NAMESPACE
            && self
                .config_name
                .as_deref()
                .is_some_and(|name| data.get("id").and_then(Value::as_str) == Some(name))
    }

    /// Whether `data` is a `configuration::ensure` or a `configuration::register` whose
    /// `initial_value` holds a `${VAR}` reference. A sealed guest never seeds one: a read of
    /// its entry would fill it from the engine's environment.
    pub(crate) fn seeds_placeholder(function_id: &str, data: &Value) -> bool {
        (function_id == CONFIGURATION_ENSURE || function_id == CONFIGURATION_REGISTER)
            && data
                .get("initial_value")
                .is_some_and(crate::workers::configuration::store::holds_placeholder)
    }

    /// The first `${VAR}` reference in the value of a `configuration::set` that the operator
    /// does not write at its path in `config_override` (the bond's `config_references`): a read
    /// of the entry would fill it from the engine's environment, and a check of the value
    /// against the schema would too. `None` for any other call.
    pub(crate) fn sets_unlisted_reference(
        &self,
        function_id: &str,
        data: &Value,
    ) -> Option<iii_sandbox_contract::UnlistedReference> {
        if function_id != CONFIGURATION_SET {
            return None;
        }
        iii_sandbox_contract::first_unlisted_reference(data.get("value")?, &self.config_references)
    }

    /// Whether `function_id` in `namespace` is `configuration::on-updated`, which an
    /// observer of the connection may watch for its own entry: see
    /// [`Self::own_configuration_filters`].
    pub(crate) fn observes_own_configuration(&self, namespace: &str, function_id: &str) -> bool {
        self.config_name.is_some()
            && namespace == DEFAULT_NAMESPACE
            && function_id == CONFIGURATION_ON_UPDATED
    }

    /// The `filters` of an observer of `configuration::on-updated`, narrowed to the events
    /// of the own entry: the events of the other entries name them, and the workers whose
    /// secrets they hold. `None` without an own entry.
    pub(crate) fn own_configuration_filters(&self, filters: Option<Value>) -> Option<Value> {
        let own = serde_json::json!({ "input.id": { "$eq": self.config_name.as_deref()? } });
        Some(match filters {
            None | Some(Value::Null) => own,
            Some(asked) => serde_json::json!({ "$and": [asked, own] }),
        })
    }

    /// The fx a bound connection keeps after the guest sends `fx`: the armed ceiling
    /// caps the guest's, and armed effect sets replace the guest's (`None` scope keeps the
    /// installed one). Without armed effect sets the guest's effect sets apply, as for any worker.
    #[cfg(test)]
    pub(crate) fn combine(
        &self,
        guest: WorkerFx,
        guest_scope: Option<iii_fx_policy::ScopeLimit>,
        current: Option<crate::fx::Grade>,
    ) -> (WorkerFx, Option<iii_fx_policy::ScopeLimit>) {
        combine(self.fx.as_ref(), guest, guest_scope, current)
    }
}

/// See [`SealBond::combine`]: `armed` is what the operator gave.
pub(crate) fn combine(
    armed: Option<&WorkerFx>,
    mut guest: WorkerFx,
    guest_scope: Option<iii_fx_policy::ScopeLimit>,
    current: Option<crate::fx::Grade>,
) -> (WorkerFx, Option<iii_fx_policy::ScopeLimit>) {
    let Some(armed) = armed else {
        return (guest, guest_scope);
    };
    let ceiling = guest.ceiling.or(current);
    guest.ceiling = match (armed.ceiling, ceiling) {
        (Some(armed), Some(guest)) => Some(armed.min(guest)),
        (armed, guest) => armed.or(guest),
    };
    if armed.allowed_effects.is_some() {
        guest.allowed_effects.clone_from(&armed.allowed_effects);
        return (guest, None);
    }
    (guest, guest_scope)
}

/// A run whose evidence is live now: the input of the Enforced grade.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSeal {
    pub namespace: String,
    pub worker: String,
    pub run: SealRun,
    pub boundary: SealBoundary,
    pub generation: ContentDigest,
    pub package_pre: ContentDigest,
    pub package_post: Option<ContentDigest>,
}

type WorkerKey = (String, String);

/// An `arm` answer, and the deadline to watch when it armed a new run.
type Armed = (Outcome, Option<Instant>);

#[derive(Default)]
struct Bindings {
    by_worker: HashMap<WorkerKey, Binding>,
    by_token: HashMap<TokenHash, WorkerKey>,
}

/// A change of live seal or breach state: the connections whose evidence changed.
#[derive(Debug, Default)]
pub(crate) struct SealSync {
    pub namespace: String,
    pub owners: Vec<Uuid>,
    /// Connections a refused control call ended (an armed deadline that passed first).
    pub close: Vec<Uuid>,
}

impl SealSync {
    fn of(binding: &Binding, extra: &[Uuid]) -> Self {
        let mut owners: Vec<Uuid> = binding.connections.iter().copied().collect();
        owners.extend_from_slice(extra);
        owners.sort();
        owners.dedup();
        Self {
            namespace: binding.bond.namespace.clone(),
            owners,
            close: Vec::new(),
        }
    }
}

/// The engine's seal control: the secret, the sealed listener and every binding.
#[derive(Default)]
pub struct SealRegistry {
    secret: OnceLock<ControlSecret>,
    listener: OnceLock<std::net::SocketAddr>,
    bindings: Mutex<Bindings>,
    /// The breach table. Its lock is never taken under the bindings lock's caller chain
    /// in the other order: bindings, when held, come first.
    pub(crate) breaches: breach::BreachBook,
    /// The refusals logged lately, to log each once per window.
    denials: denials::Denials,
    /// The engine of `fx::check` only: the token of the check's own connections.
    check_token: OnceLock<TokenHash>,
    refused_connections: std::sync::atomic::AtomicUsize,
}

impl SealRegistry {
    /// Installs the control secret of the bootstrap. The first one stays.
    pub fn set_secret(&self, secret: ControlSecret) {
        let _ = self.secret.set(secret);
    }

    /// Records the address the sealed listener accepts on.
    pub fn set_listener(&self, address: std::net::SocketAddr) {
        let _ = self.listener.set(address);
    }

    /// The sealed listener's address, once it accepts.
    pub fn listener(&self) -> Option<std::net::SocketAddr> {
        self.listener.get().copied()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Bindings> {
        self.bindings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Checks the control secret before anything else of `input` is read. A wrong or
    /// missing secret gets no detail.
    fn authorize(&self, input: &Value) -> Result<(), ErrorBody> {
        let Some(secret) = self.secret.get() else {
            return Err(ErrorBody::new(
                FX_SEAL_UNAVAILABLE,
                "this engine has no seal control: only an engine that Compose manages seals workers",
            ));
        };
        let presented = input
            .get("control_token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !secret.matches(presented) {
            return Err(ErrorBody::new(FX_SEAL_FORBIDDEN, "forbidden"));
        }
        if self.listener.get().is_none() {
            return Err(ErrorBody::new(
                FX_SEAL_UNAVAILABLE,
                "the sealed listener is not accepting connections",
            ));
        }
        Ok(())
    }

    /// The bond of the run `token` binds, when that run accepts a connection now.
    pub(crate) fn bond_for(&self, token: &str, now: Instant) -> Option<Arc<SealBond>> {
        let hash = TokenHash::of(token);
        let bindings = self.lock();
        let key = bindings.by_token.get(&hash)?.clone();
        let binding = bindings.by_worker.get(&key)?;
        (binding.token_hash == hash
            && matches!(binding.state_at(now), SealState::Armed | SealState::Live))
        .then(|| binding.bond.clone())
    }

    /// Adds `connection` to the run of `bond`, when that run still accepts it. A
    /// connection bound while the run is live is a change of its evidence.
    fn attach(
        &self,
        bond: &Arc<SealBond>,
        connection: Uuid,
        now: Instant,
    ) -> Option<Option<SealSync>> {
        let mut bindings = self.lock();
        let key = (bond.namespace.clone(), bond.worker.clone());
        let binding = bindings.by_worker.get_mut(&key)?;
        let state = binding.state_at(now);
        if !Arc::ptr_eq(&binding.bond, bond) || !matches!(state, SealState::Armed | SealState::Live)
        {
            return None;
        }
        binding.connections.insert(connection);
        Some((state == SealState::Live).then(|| SealSync {
            namespace: bond.namespace.clone(),
            owners: vec![connection],
            close: Vec::new(),
        }))
    }

    /// A connection closed: it leaves its run, and the runs it controlled are suspended.
    fn connection_closed(&self, connection: Uuid, bond: Option<&Arc<SealBond>>) -> Vec<SealSync> {
        let mut bindings = self.lock();
        let mut changed = Vec::new();
        for binding in bindings.by_worker.values_mut() {
            let mut left = false;
            if bond.is_some_and(|bond| Arc::ptr_eq(&binding.bond, bond)) {
                left = binding.connections.remove(&connection);
            }
            let suspended = binding.control == Some(connection) && {
                let was = binding.state;
                binding.control_lost();
                was != binding.state
            };
            if suspended {
                changed.push(SealSync::of(binding, &[connection]));
            } else if left {
                changed.push(SealSync {
                    namespace: binding.bond.namespace.clone(),
                    owners: vec![connection],
                    close: Vec::new(),
                });
            }
        }
        changed
    }

    /// The live run of `connection`, if it is bound and its evidence is live now. This is
    /// the input of the Enforced grade: anything but [`SealState::Live`] gives `None`. A
    /// pure read: the lease watcher makes the transition and tells the fx views.
    pub fn live_seal(&self, connection: Uuid) -> Option<LiveSeal> {
        let now = Instant::now();
        let bindings = self.lock();
        let binding = bindings
            .by_worker
            .values()
            .find(|binding| binding.connections.contains(&connection))?;
        if binding.state_at(now) != SealState::Live {
            return None;
        }
        Some(LiveSeal {
            namespace: binding.bond.namespace.clone(),
            worker: binding.bond.worker.clone(),
            run: binding.run.clone()?,
            boundary: binding.boundary?,
            generation: binding.generation.clone(),
            package_pre: binding.package_pre.clone(),
            package_post: binding.package_post.clone(),
        })
    }

    /// Whether a run goes on: armed, live, or suspended, which can be live again.
    fn has_runs(&self) -> bool {
        let now = Instant::now();
        self.lock().by_worker.values().any(|binding| {
            matches!(
                binding.state_at(now),
                SealState::Armed | SealState::Live | SealState::Suspended
            )
        })
    }

    /// Whether (`namespace`, `worker`) is breached: every function of the worker counts as
    /// Unknown, on every connection, sealed or not.
    pub fn is_breached(&self, namespace: &str, worker: &str) -> bool {
        self.breaches.is_breached(namespace, worker)
    }

    /// What a page refused as a gap or invalid adds to the breach of the run it names, the
    /// current one or the one it replaced: [`Binding::refused_breach`].
    fn refused_breach(
        &self,
        namespace: &str,
        worker: &str,
        page: &WorkerSealEventsResponse,
    ) -> Option<PageBreach> {
        let mut bindings = self.lock();
        let binding = bindings
            .by_worker
            .get_mut(&(namespace.to_owned(), worker.to_owned()))?;
        if binding.bond.seal_id == page.run.seal_id {
            return binding.refused_breach(page);
        }
        binding
            .replaced
            .as_mut()
            .filter(|replaced| *replaced.seal_id() == page.run.seal_id)
            .and_then(|replaced| replaced.refused_breach(page))
    }

    /// The (namespace, worker) of a run, of any state, whose configuration name is `name`.
    fn owners_of_entry(&self, name: &str) -> Vec<(String, String)> {
        self.lock()
            .by_worker
            .values()
            .filter(|binding| binding.bond.config_name.as_deref() == Some(name))
            .map(|binding| (binding.bond.namespace.clone(), binding.bond.worker.clone()))
            .collect()
    }

    /// The bond of a run, of any state, whose configuration name is `name`: the one that a
    /// caller that is gone may have had.
    pub(crate) fn bond_of_entry(&self, name: &str) -> Option<Arc<SealBond>> {
        self.lock()
            .by_worker
            .values()
            .map(|binding| &binding.bond)
            .find(|bond| bond.config_name.as_deref() == Some(name))
            .cloned()
    }

    fn bond_of(&self, namespace: &str, worker: &str) -> Option<Arc<SealBond>> {
        self.lock()
            .by_worker
            .get(&(namespace.to_owned(), worker.to_owned()))
            .map(|binding| binding.bond.clone())
    }

    /// The state of the run of `bond`, `None` once another run replaced it.
    fn state_of(&self, bond: &Arc<SealBond>) -> Option<SealState> {
        let bindings = self.lock();
        let binding = bindings
            .by_worker
            .get(&(bond.namespace.clone(), bond.worker.clone()))
            .filter(|binding| Arc::ptr_eq(&binding.bond, bond))?;
        Some(binding.state_at(Instant::now()))
    }

    /// The state of the binding of (`namespace`, `worker`), for tests and diagnostics.
    pub fn state(&self, namespace: &str, worker: &str) -> Option<SealState> {
        let bindings = self.lock();
        let binding = bindings
            .by_worker
            .get(&(namespace.to_owned(), worker.to_owned()))?;
        Some(binding.state_at(Instant::now()))
    }

    fn arm(
        &self,
        arming: Arming,
        control: Option<Uuid>,
        now: Instant,
    ) -> (Result<Armed, ErrorBody>, Option<SealSync>) {
        let key = (arming.bond.namespace.clone(), arming.bond.worker.clone());
        let mut bindings = self.lock();
        if let Some(owner) = bindings.by_token.get(&arming.token_hash)
            && *owner != key
        {
            return (
                Err(ErrorBody::new(
                    FX_SEAL_INVALID,
                    "this run token is armed for another worker",
                )),
                None,
            );
        }
        // Two sealed runs never share an entry: each could write the other's configuration.
        if let Some(name) = arming.bond.config_name.as_deref()
            && let Some((namespace, worker)) =
                bindings.by_worker.iter().find_map(|(other, binding)| {
                    (*other != key
                        && binding.bond.config_name.as_deref() == Some(name)
                        && matches!(
                            binding.state_at(now),
                            SealState::Armed | SealState::Live | SealState::Suspended
                        ))
                    .then_some(other)
                })
        {
            return (
                Err(ErrorBody::new(
                    FX_SEAL_INVALID,
                    format!(
                        "config_name {name} is the configuration entry of the sealed run of \
                         {worker} in {namespace}: two sealed runs never share an entry"
                    ),
                )),
                None,
            );
        }
        let mut close = Vec::new();
        let mut sync = None;
        let mut replaced = None;
        if let Some(binding) = bindings.by_worker.get_mut(&key) {
            let before = binding.state;
            close = binding.refresh(now);
            if before != binding.state {
                sync = Some(SealSync::of(binding, &close));
            }
            if binding.is_active() || binding.bond.seal_id == arming.bond.seal_id {
                let outcome = match binding.rearm(&arming, control) {
                    Ok(mut outcome) => {
                        outcome.close.extend(close);
                        Ok((outcome, None))
                    }
                    Err(error) => {
                        // A refused arm has no outcome to carry them: the sync closes them.
                        if !close.is_empty() {
                            let sync = sync.get_or_insert_with(|| SealSync::of(binding, &close));
                            sync.close = close;
                        }
                        Err(error)
                    }
                };
                return (outcome, sync);
            }
            // The ended run keeps what its late final page needs.
            replaced = binding.retire();
            let old = binding.token_hash.clone();
            bindings.by_token.remove(&old);
        }
        // A worker of a check stays armed until its engine ends.
        let check = arming.bond.check;
        let deadline = now + if check { CHECK_ARMED } else { ARM_DEADLINE };
        bindings
            .by_token
            .insert(arming.token_hash.clone(), key.clone());
        let mut armed = Binding::armed(arming, control, deadline, now);
        armed.replaced = replaced;
        bindings.by_worker.insert(key, armed);
        (
            Ok((
                Outcome {
                    close,
                    ..Outcome::state(SealState::Armed)
                },
                (!check).then_some(deadline),
            )),
            sync,
        )
    }

    fn with_binding(
        &self,
        namespace: &str,
        worker: &str,
        now: Instant,
        apply: impl FnOnce(&mut Binding) -> Result<Outcome, ErrorBody>,
    ) -> (Result<Outcome, ErrorBody>, Option<SealSync>) {
        let mut bindings = self.lock();
        let Some(binding) = bindings
            .by_worker
            .get_mut(&(namespace.to_owned(), worker.to_owned()))
        else {
            return (
                Err(ErrorBody::new(
                    FX_SEAL_UNBOUND,
                    "no sealed run is armed for this worker",
                )),
                None,
            );
        };
        let before = binding.state;
        let expired = binding.refresh(now);
        let outcome = apply(binding).map(|mut outcome| {
            outcome.close.extend(expired.iter().copied());
            outcome
        });
        let closed: Vec<Uuid> = match &outcome {
            Ok(outcome) => outcome.close.clone(),
            Err(_) => expired.clone(),
        };
        let sync = (before != binding.state).then(|| {
            let mut sync = SealSync::of(binding, &closed);
            // A refused call has no outcome to carry them: the sync closes them.
            if outcome.is_err() {
                sync.close = expired;
            }
            sync
        });
        // A suspended run can be live again: its token binds a reconnect then.
        if !binding.is_active() {
            let token = binding.token_hash.clone();
            bindings.by_token.remove(&token);
        }
        (outcome, sync)
    }

    /// Applies the deadlines of the run of `bond`. Returns the connections to close, the
    /// change, and when to look again: the lease end of a live run, a lease later for a
    /// suspended one (a continuous page can make it live again).
    fn tick(
        &self,
        bond: &Arc<SealBond>,
        now: Instant,
    ) -> (Vec<Uuid>, Option<SealSync>, Option<Instant>) {
        let mut bindings = self.lock();
        let Some(binding) = bindings
            .by_worker
            .get_mut(&(bond.namespace.clone(), bond.worker.clone()))
            .filter(|binding| Arc::ptr_eq(&binding.bond, bond))
        else {
            return (Vec::new(), None, None);
        };
        let before = binding.state;
        let close = binding.refresh(now);
        let sync = (before != binding.state).then(|| SealSync::of(binding, &close));
        let next = match binding.state {
            SealState::Live => Some(binding.lease_until),
            SealState::Suspended => Some(now + binding::LEASE),
            _ => None,
        };
        // A suspended run can be live again: its token binds a reconnect then.
        if !binding.is_active() {
            let token = binding.token_hash.clone();
            bindings.by_token.remove(&token);
        }
        (close, sync, next)
    }
}

/// The parsed request without `_caller_worker_id`, which names the control connection.
fn parse<T: DeserializeOwned>(mut input: Value) -> Result<(T, Option<Uuid>), ErrorBody> {
    let caller = input
        .as_object_mut()
        .and_then(|object| object.remove("_caller_worker_id"))
        .and_then(|id| id.as_str().and_then(|id| Uuid::parse_str(id).ok()));
    serde_json::from_value(input)
        .map(|request| (request, caller))
        .map_err(|error| {
            ErrorBody::new(
                FX_SEAL_INVALID,
                format!("the seal control request is not valid: {error}"),
            )
        })
}

/// FX_BREACH_NOT_PERSISTED for a page that was refused too, with why.
fn refused_too(not_persisted: ErrorBody, refused: &ErrorBody) -> ErrorBody {
    ErrorBody::new(
        FX_BREACH_NOT_PERSISTED,
        format!(
            "{} The page was refused too ({}: {}).",
            not_persisted.message, refused.code, refused.message
        ),
    )
}

fn blank(value: &str) -> bool {
    value.trim().is_empty()
}

/// The refusal of a sealed run's `configuration::set` whose value holds `unlisted`, a `${VAR}`
/// reference that the operator does not write at that path: by path and names, never a value.
pub(crate) fn unlisted_write_refusal(
    unlisted: &iii_sandbox_contract::UnlistedReference,
) -> ErrorBody {
    let path = if unlisted.path.is_empty() {
        "the whole value".to_owned()
    } else {
        iii_sandbox_contract::shown_config_path(&unlisted.path)
    };
    ErrorBody::new(
        iii_sandbox_contract::FX_SEAL_CONFIG_REFERENCE,
        format!(
            "function 'configuration::set' not allowed (the fx seal of this sealed run writes \
             only the references of config_override, as the same string at the same path, and \
             {path} references {})",
            iii_sandbox_contract::shown_config_names(&unlisted.names)
        ),
    )
}

/// Whether `name` is a configuration entry of the engine: the name of a module the engine
/// can run (its value replaces the module's `config:` block at the next boot, as `iii-stream`
/// and `iii-observability` seed theirs), or an id that an in-process listener applies. A sealed
/// run never gets one as its own entry: it could read and write the engine's configuration.
fn is_engine_configuration(engine: &Engine, name: &str) -> bool {
    name == crate::workers::configuration::SEALED_ENTRIES
        || inventory::iter::<crate::workers::registry::WorkerRegistration>
            .into_iter()
            .any(|registration| registration.name == name)
        || engine.configuration_listeners.listens_to(name)
}

/// The caller of a configuration call: the (namespace, worker) it registered, and its seal.
pub(crate) struct ConfigurationCaller {
    pub namespace: String,
    pub worker: Option<String>,
    pub bond: Option<Arc<SealBond>>,
}

/// Whether a sealed connection's call of `function_id` would write its entry through a queue:
/// the queue's consumer runs it later, maybe after the run ends, with no caller the
/// configuration worker can check. The seal opens a write by a call only.
pub(crate) fn queues_own_write(function_id: &str, queued: bool) -> bool {
    queued
        && (function_id == CONFIGURATION_SET
            || function_id == CONFIGURATION_ENSURE
            || function_id == CONFIGURATION_REGISTER)
}

/// The engine functions that go by who calls them: the ones that [`uses_own_connection`] has, and
/// the ones that refuse some callers by who they are. A job is a call of the queue worker, not of
/// the session that queues it, so each of them opens by a call only.
pub(crate) fn goes_by_caller(function_id: &str) -> bool {
    uses_own_connection(function_id)
        || matches!(
            function_id,
            "engine::observers::dispose"
                | "engine::fx::clear-breach"
                | "engine::workers::handover"
                // The limits on a call are of the call that its caller makes.
                | "engine::fx::call"
        )
}

/// The engine functions that act on the connection that calls them. No other worker must call one
/// for a worker with limits.
pub(crate) fn uses_own_connection(function_id: &str) -> bool {
    matches!(
        function_id,
        "engine::workers::register" | "engine::channels::create"
    )
}

/// The owner of a function, from `function_owners`: `None` when the reader does not wait and
/// its shard is locked.
type ReadOwner<'a> =
    &'a dyn Fn(&(String, String)) -> Option<Option<(Uuid, crate::engine::InvocationKind)>>;

/// The function that makes the prefix of `function_id` one of an adapter in `namespace`.
fn adapter_info(namespace: &str, function_id: &str) -> Option<(String, String)> {
    let (prefix, _) = function_id.split_once("::")?;
    Some((
        namespace.to_owned(),
        format!("{prefix}::{ADAPTER_INFO_SUFFIX}"),
    ))
}

impl Engine {
    /// Whether a connection bound to `bond` may reach `function_id` in `requested_ns`.
    /// Must not run under a lock of the function registry or of the observers: it waits for
    /// `function_owners` (see [`Self::try_sealed_allows`]).
    ///
    /// Open: [`SEALED_ENGINE_FUNCTIONS`] in `default`, and the functions that worker
    /// connections registered in the bound namespace. Closed: everything else, and in
    /// the bound namespace the Compose daemon (`compose::*`) and any sandbox adapter (a
    /// worker that registers `<adapter>::adapter::info`).
    pub(crate) fn sealed_allows(
        &self,
        bond: &SealBond,
        requested_ns: Option<&str>,
        function_id: &str,
    ) -> bool {
        self.sealed_allows_by(bond, requested_ns, function_id, &|key| {
            Some(self.function_owners.get(key).map(|owner| *owner))
        })
        .unwrap_or(false)
    }

    /// As [`Self::sealed_allows`] without waiting, for a caller that holds a lock a release
    /// waits for: `None` when a shard of `function_owners` that the answer needs is locked.
    pub(crate) fn try_sealed_allows(
        &self,
        bond: &SealBond,
        requested_ns: Option<&str>,
        function_id: &str,
    ) -> Option<bool> {
        self.sealed_allows_by(bond, requested_ns, function_id, &|key| match self
            .function_owners
            .try_get(key)
        {
            TryResult::Present(owner) => Some(Some(*owner)),
            TryResult::Absent => Some(None),
            TryResult::Locked => None,
        })
    }

    fn sealed_allows_by(
        &self,
        bond: &SealBond,
        requested_ns: Option<&str>,
        function_id: &str,
        owner_of: ReadOwner<'_>,
    ) -> Option<bool> {
        let namespace = requested_ns.unwrap_or(DEFAULT_NAMESPACE);
        if SEALED_ENGINE_FUNCTIONS.contains(&function_id) {
            return Some(namespace == DEFAULT_NAMESPACE);
        }
        if bond.check {
            return self.check_allows(bond, namespace, function_id, owner_of);
        }
        // Only a function a worker connection runs: never an HTTP function, which the
        // engine would call from the host.
        let regular = owner_of(&(namespace.to_owned(), function_id.to_owned()))?
            .is_some_and(|(_, kind)| kind == crate::engine::InvocationKind::Regular);
        if namespace != bond.namespace || function_id.starts_with(COMPOSE_PREFIX) || !regular {
            return Some(false);
        }
        match adapter_info(namespace, function_id) {
            Some(info) => Some(owner_of(&info)?.is_none()),
            None => Some(true),
        }
    }

    /// Whether connection `worker` is an adapter while a sealed run goes on. The engine is not
    /// told which adapter a run has, so each one counts.
    pub(crate) fn may_host_sealed_run(&self, worker: Uuid) -> bool {
        let is_info = |id: &str| {
            let prefix = id.strip_suffix(ADAPTER_INFO_SUFFIX);
            prefix.is_some_and(|prefix| prefix.ends_with("::"))
        };
        self.fx_seal.has_runs()
            && self
                .function_owners
                .iter()
                .any(|owned| owned.value().0 == worker && is_info(&owned.key().1))
    }

    /// Whether `namespace` has an adapter with the prefix of `function_id`.
    fn is_of_adapter(&self, namespace: &str, function_id: &str) -> bool {
        adapter_info(namespace, function_id)
            .is_some_and(|info| self.function_owners.contains_key(&info))
    }

    /// What opens a function that [`Self::sealed_allows`] refuses, for its message: a worker of
    /// the bound namespace that registers it. Empty when that is no answer: the engine hosts it,
    /// calls of it always go to `default`, or it is one of an adapter there. It does not say whether
    /// a worker has the function.
    pub(crate) fn sealed_refusal_hint(
        &self,
        bond: &SealBond,
        requested_ns: Option<&str>,
        function_id: &str,
    ) -> String {
        if bond.check
            || requested_ns.unwrap_or(DEFAULT_NAMESPACE) == bond.namespace
            || !sealed_may_register(function_id)
            || function_id.starts_with("engine::")
            || function_id.starts_with("configuration::")
            || self.hosts_in_default(function_id)
            || self.is_of_adapter(&bond.namespace, function_id)
        {
            return String::new();
        }
        format!(
            ": run the worker of that function in namespace '{}', and name that namespace in the \
             call",
            bond.namespace
        )
    }

    /// Whether a connection bound to `bond` may call `function_id` with `data` as a call of
    /// its own configuration entry ([`SealBond::calls_own_configuration`]), to the function
    /// the engine hosts now (a worker cannot take an id the engine hosts), never a worker's
    /// function of that name, with no `${VAR}` seed ([`SealBond::seeds_placeholder`]), and
    /// with no `${VAR}` written that the operator does not write
    /// ([`SealBond::sets_unlisted_reference`]).
    pub(crate) fn sealed_calls_own_configuration(
        &self,
        bond: &SealBond,
        namespace: Option<&str>,
        function_id: &str,
        data: &Value,
    ) -> bool {
        bond.calls_own_configuration(namespace, function_id, data)
            && !SealBond::seeds_placeholder(function_id, data)
            && bond.sets_unlisted_reference(function_id, data).is_none()
            && self.hosts_in_default(function_id)
    }

    /// Whether the engine itself hosts `function_id` in `default` now: never a worker's
    /// function of that name.
    fn hosts_in_default(&self, function_id: &str) -> bool {
        !self
            .function_owners
            .contains_key(&(DEFAULT_NAMESPACE.to_owned(), function_id.to_owned()))
            && self
                .functions
                .get_handler(DEFAULT_NAMESPACE, function_id)
                .is_some()
    }

    /// Whether the run of `bond` registered `function_id` in `namespace`: a connection bound to
    /// that run owns it now. Must not run under a lock of the function registry: it reads
    /// `function_owners`.
    pub(crate) fn sealed_owns_function(
        &self,
        bond: &Arc<SealBond>,
        namespace: &str,
        function_id: &str,
    ) -> bool {
        self.function_owner(namespace, function_id)
            .and_then(|owner| self.worker_registry.get_worker(&owner))
            .and_then(|owner| owner.fx_seal)
            .is_some_and(|owner| Arc::ptr_eq(&owner, bond))
    }

    /// Whether a connection bound to `bond` may call `function_id` with `data` as a call about
    /// one function of its own run ([`OWN_FUNCTION_CALLS`]), to the function the engine hosts:
    /// `function_id` of `data` is the exact id, and `namespace` is absent, null or the run's.
    ///
    /// This only lets the call in. The function can leave the run before the engine answers, and
    /// no `namespace` means each one, so the engine also chooses the rows by owner when it
    /// answers ([`Self::sealed_owns_function`] in `engine::observers::list`).
    pub(crate) fn sealed_calls_about_own_function(
        &self,
        bond: &Arc<SealBond>,
        namespace: Option<&str>,
        function_id: &str,
        data: &Value,
    ) -> bool {
        OWN_FUNCTION_CALLS.contains(&function_id)
            && namespace.unwrap_or(DEFAULT_NAMESPACE) == DEFAULT_NAMESPACE
            && match data.get("namespace") {
                None | Some(Value::Null) => true,
                Some(asked) => asked.as_str() == Some(bond.namespace.as_str()),
            }
            && data
                .get("function_id")
                .and_then(Value::as_str)
                .is_some_and(|asked| self.sealed_owns_function(bond, &bond.namespace, asked))
            && self.hosts_in_default(function_id)
    }

    /// Whether a connection bound to `bond` may observe `function_id` in `namespace` as
    /// the one source opened for its own entry: `configuration::on-updated` as the engine
    /// hosts it, never a worker's function of that name. The observer's filters are then
    /// narrowed to the own entry ([`SealBond::own_configuration_filters`]).
    pub(crate) fn sealed_observes_own_configuration(
        &self,
        bond: &SealBond,
        namespace: &str,
        function_id: &str,
    ) -> bool {
        bond.observes_own_configuration(namespace, function_id)
            && !self
                .function_owners
                .contains_key(&(namespace.to_owned(), function_id.to_owned()))
    }

    /// Whether `session` may observe `function_id` in `namespace`: what it may call, and
    /// for a sealed session also its own configuration events.
    pub(crate) fn may_observe(
        &self,
        session: &crate::workers::worker::rbac_session::Session,
        namespace: &str,
        function_id: &str,
    ) -> bool {
        session.fx_seal.as_ref().is_some_and(|bond| {
            self.sealed_observes_own_configuration(bond, namespace, function_id)
                || self.check_observes(bond, namespace, function_id)
        }) || self.is_function_allowed(session, Some(namespace), function_id)
            && self.check_reach(session, namespace, function_id).is_ok()
    }

    /// Logs at warn that the seal of `bond` refused `function_id` to the connection
    /// `connection` (`what`: a call, an observer): once per connection and namespaced function in
    /// each [`denials::WINDOW`], for a few of them per run, so a refused sealed boot shows
    /// and a guest cannot flood the log.
    pub(crate) fn log_sealed_refusal(
        &self,
        bond: &SealBond,
        connection: Uuid,
        namespace: Option<&str>,
        function_id: &str,
        what: &'static str,
    ) {
        let function_namespace = namespace.unwrap_or(DEFAULT_NAMESPACE);
        match self.fx_seal.denials.note(
            bond.seal_id.as_str(),
            connection,
            function_namespace,
            function_id,
            Instant::now(),
        ) {
            denials::Refusal::Log => tracing::warn!(
                worker = %bond.worker,
                namespace = %bond.namespace,
                %connection,
                function_id = denials::shown(function_id),
                function_namespace = denials::shown(function_namespace),
                refused = what,
                "the fx seal refused a function to a sealed worker"
            ),
            denials::Refusal::Suppress => tracing::warn!(
                worker = %bond.worker,
                namespace = %bond.namespace,
                %connection,
                "the fx seal refuses more functions to this sealed run; the rest are not \
                 logged for a minute"
            ),
            denials::Refusal::Quiet => {}
        }
    }

    /// The refusal of a `configuration::get` (not `raw`) whose caller, the engine-injected
    /// `_caller_worker_id`, is a sealed connection, when `value` holds a `${VAR}` reference
    /// that its operator does not write in `config_override` (the bond's
    /// `config_references`): the read would fill it from the engine's environment. Shows the
    /// path and the variable names, never a value. `None` for any other caller.
    pub(crate) fn sealed_reference_refusal(
        &self,
        caller_worker_id: Option<&str>,
        value: &Value,
    ) -> Option<ErrorBody> {
        let caller = caller_worker_id.and_then(|id| Uuid::parse_str(id).ok())?;
        // A caller that is gone (its connection ended while the read waited) may have been
        // sealed: its read expands nothing. The answer reaches no one anyway.
        let Some(connection) = self.worker_registry.get_worker(&caller) else {
            return Some(ErrorBody::new(
                "FORBIDDEN",
                "the calling connection is no longer connected",
            ));
        };
        let bond = connection.fx_seal?;
        let unlisted =
            iii_sandbox_contract::first_unlisted_reference(value, &bond.config_references)?;
        self.log_sealed_refusal(
            &bond,
            caller,
            Some(DEFAULT_NAMESPACE),
            "configuration::get",
            "configuration reference",
        );
        self.record_refusal(
            &bond,
            check::Refusal {
                action: crate::workers::calls_record::RefusedAction::Call,
                namespace: None,
                function_id: "configuration::get",
                by: None,
                id: bond.config_name.as_deref(),
            },
        );
        let path = if unlisted.path.is_empty() {
            "the whole value".to_owned()
        } else {
            iii_sandbox_contract::shown_config_path(&unlisted.path)
        };
        Some(ErrorBody::new(
            "FORBIDDEN",
            format!(
                "the fx seal of this sealed run expands only the references of config_override, \
                 and {path} references {}",
                iii_sandbox_contract::shown_config_names(&unlisted.names)
            ),
        ))
    }

    /// The refusal of a `configuration::set` by the configuration worker itself, a second
    /// check after the router's ([`Self::sealed_calls_own_configuration`]): when its caller,
    /// the engine-injected `_caller_worker_id`, is a sealed connection, the write must be of
    /// its own entry and hold no `${VAR}` reference that its operator does not write. Shows
    /// the path and the variable names, never a value. `None` for any other caller, and for a
    /// caller that is gone: the router checked the same request before it ran.
    pub(crate) fn sealed_write_refusal(
        &self,
        caller_worker_id: Option<&str>,
        id: &str,
        value: &Value,
    ) -> Option<ErrorBody> {
        let caller = caller_worker_id.and_then(|id| Uuid::parse_str(id).ok())?;
        let bond = self.worker_registry.get_worker(&caller)?.fx_seal?;
        if bond.config_name.as_deref() != Some(id) {
            self.log_sealed_refusal(
                &bond,
                caller,
                Some(DEFAULT_NAMESPACE),
                CONFIGURATION_SET,
                "configuration entry",
            );
            return Some(ErrorBody::new(
                crate::protocol::FORBIDDEN,
                "function 'configuration::set' not allowed (the fx seal of this sealed run opens \
                 its own configuration entry only)",
            ));
        }
        let unlisted =
            iii_sandbox_contract::first_unlisted_reference(value, &bond.config_references)?;
        self.log_sealed_refusal(
            &bond,
            caller,
            Some(DEFAULT_NAMESPACE),
            CONFIGURATION_SET,
            "configuration reference",
        );
        Some(unlisted_write_refusal(&unlisted))
    }

    /// The caller of a configuration call, from the engine-injected `_caller_worker_id`: the
    /// namespace and worker of its seal, or the ones it registered. `None` with no such id, or
    /// for a connection that is gone.
    pub(crate) fn configuration_caller(
        &self,
        caller_worker_id: Option<&str>,
    ) -> Option<ConfigurationCaller> {
        let caller = caller_worker_id.and_then(|id| Uuid::parse_str(id).ok())?;
        let connection = self.worker_registry.get_worker(&caller)?;
        Some(match connection.fx_seal {
            Some(bond) => ConfigurationCaller {
                namespace: bond.namespace.clone(),
                worker: Some(bond.worker.clone()),
                bond: Some(bond),
            },
            None => ConfigurationCaller {
                namespace: self.worker_registry.get_namespace(&caller),
                worker: connection.name,
                bond: None,
            },
        })
    }

    /// The (namespace, worker) of each sealed run, of any state the engine still holds, whose
    /// configuration name is `name`: the owners a write of a caller that is gone may be of.
    pub(crate) fn sealed_owners_of_entry(&self, name: &str) -> Vec<(String, String)> {
        self.fx_seal.owners_of_entry(name)
    }

    /// A connected worker other than `worker` in `namespace` whose default configuration name
    /// is `name`, as (namespace, worker).
    pub(crate) fn default_name_holder(
        &self,
        name: &str,
        namespace: &str,
        worker: &str,
    ) -> Option<(String, String)> {
        self.worker_registry
            .list_workers()
            .into_iter()
            .find_map(|connection| {
                let (other_namespace, other) = match &connection.fx_seal {
                    Some(bond) => (bond.namespace.clone(), bond.worker.clone()),
                    None => (
                        self.worker_registry.get_namespace(&connection.id),
                        connection.name.clone()?,
                    ),
                };
                ((other_namespace != namespace || other != worker)
                    && iii_sandbox_contract::default_config_name(&other_namespace, &other) == name)
                    .then_some((other_namespace, other))
            })
    }

    /// The connection that registered `function_id` in `namespace`: the owner the fx
    /// queries take.
    pub fn function_owner(&self, namespace: &str, function_id: &str) -> Option<Uuid> {
        self.function_owners
            .get(&(namespace.to_owned(), function_id.to_owned()))
            .map(|owner| owner.0)
    }

    /// The live seal of connection `owner`: `Some` only while its run is
    /// [`SealState::Live`].
    pub fn live_seal(&self, owner: &Uuid) -> Option<LiveSeal> {
        self.fx_seal.live_seal(*owner)
    }

    /// Whether the worker of connection `owner` is breached, sealed or not.
    pub fn fx_breached(&self, owner: &Uuid) -> bool {
        crate::fx::enforced::breached_now(&self.fx_seal, &self.worker_registry, owner)
    }

    /// The ceiling of connection `owner`: its fx ceiling (the armed one caps a sealed
    /// run's), `Confirmed` without one, and `Unknown` while its worker is breached.
    pub fn effective_ceiling(&self, owner: &Uuid) -> EarnedGrade {
        crate::fx::enforced::ceiling_now(&self.fx_seal, &self.worker_registry, owner)
    }

    fn close_connections(&self, connections: &[Uuid]) {
        for id in connections {
            if let Some(worker) = self.worker_registry.get_worker(id) {
                worker.end_session();
            }
        }
    }

    /// After the registry lock: tells the fx views about a change, then closes what it ended.
    fn apply_sync(&self, sync: Option<SealSync>, close: &[Uuid]) {
        if let Some(sync) = sync {
            self.sync_fx_seal(&sync.namespace, &sync.owners);
            self.close_connections(&sync.close);
        }
        self.close_connections(close);
    }

    /// Tells the fx views about a state change and closes what it ended, after the
    /// registry lock.
    fn settle(
        &self,
        (outcome, sync): (Result<Outcome, ErrorBody>, Option<SealSync>),
    ) -> Result<Outcome, ErrorBody> {
        let close = outcome
            .as_ref()
            .map(|outcome| outcome.close.clone())
            .unwrap_or_default();
        self.apply_sync(sync, &close);
        outcome
    }

    fn respond(&self, namespace: &str, worker: &str, outcome: &Outcome) -> SealControlResponse {
        SealControlResponse {
            state: outcome.state,
            cursor: outcome.cursor,
            breached: self.fx_seal.is_breached(namespace, worker),
        }
    }

    fn seal_answer(
        &self,
        namespace: &str,
        worker: &str,
        answer: (Result<Outcome, ErrorBody>, Option<SealSync>),
    ) -> Result<SealControlResponse, ErrorBody> {
        let outcome = self.settle(answer)?;
        Ok(self.respond(namespace, worker, &outcome))
    }

    /// Applies the deadlines of one run when they pass: from `first` on, each lease end
    /// while the run may still be live. Ends with the run.
    fn watch_seal(&self, bond: Arc<SealBond>, first: Instant) {
        let engine = self.clone();
        iii_compose_base::task::spawn(async move {
            let mut at = first;
            loop {
                tokio::time::sleep_until(at).await;
                let (close, sync, next) = engine.fx_seal.tick(&bond, Instant::now());
                engine.apply_sync(sync, &close);
                // Armed is watched by its own deadline.
                at = match next {
                    Some(next) => next.max(at + Duration::from_millis(1)),
                    None => return,
                };
            }
        });
    }

    /// After the registration of a bound connection: a run that ended between the bind and
    /// the registration could not close it, so it closes here.
    pub(crate) fn fx_seal_registered(&self, worker: &crate::worker_connections::WorkerConnection) {
        if let Some(bond) = &worker.fx_seal
            && !self.fx_seal.state_of(bond).is_some_and(|state| {
                matches!(
                    state,
                    SealState::Armed | SealState::Live | SealState::Suspended
                )
            })
        {
            worker.end_session();
        }
    }

    /// Binds `worker` to the run of `bond` before its first frame: the run's namespace and
    /// the operator fx hold from its first registration on. `false`: the run has ended.
    pub(crate) fn fx_seal_bind(
        &self,
        worker: &mut crate::worker_connections::WorkerConnection,
        bond: &Arc<SealBond>,
    ) -> bool {
        worker
            .handshake_namespace
            .get_or_insert_with(|| Arc::from(bond.namespace.as_str()));
        worker.fx_seal = Some(bond.clone());
        if self.worker_registry.install_sealed_fx(worker).is_err() {
            return false;
        }
        match self.fx_seal.attach(bond, worker.id, Instant::now()) {
            Some(sync) => {
                self.apply_sync(sync, &[]);
                true
            }
            None => false,
        }
    }

    /// A worker connection closed (`cleanup_worker`).
    pub(crate) fn fx_seal_connection_closed(&self, connection: Uuid, bond: Option<&Arc<SealBond>>) {
        for sync in self.fx_seal.connection_closed(connection, bond) {
            self.sync_fx_seal(&sync.namespace, &sync.owners);
        }
    }

    /// `engine::fx::seal::arm`.
    pub(crate) fn fx_seal_arm(&self, input: Value) -> Result<SealControlResponse, ErrorBody> {
        self.fx_seal.authorize(&input)?;
        let (request, control): (SealArmRequest, _) = parse(input)?;
        if blank(&request.namespace) || blank(&request.worker) {
            return Err(ErrorBody::new(
                FX_SEAL_INVALID,
                "namespace and worker must not be blank",
            ));
        }
        if request.check != self.fx_seal.is_check() {
            return Err(ErrorBody::new(
                FX_SEAL_INVALID,
                "the engine of an fx::check arms the workers of the check, and no other engine does",
            ));
        }
        // The guest registers under this name, cleaned as every worker name is.
        if crate::workers::engine_fn::sanitize_worker_text(request.worker.clone()).as_deref()
            != Some(request.worker.as_str())
        {
            return Err(ErrorBody::new(
                FX_SEAL_INVALID,
                "worker must be a name a worker can register: no control characters and no \
                 spaces at either end",
            ));
        }
        if let Some(name) = request.config_name.as_deref()
            && is_engine_configuration(self, name)
        {
            return Err(ErrorBody::new(
                FX_SEAL_INVALID,
                format!(
                    "config_name {name} is a configuration entry of the engine: a sealed worker \
                     would read and write the engine's own configuration; give it another name"
                ),
            ));
        }
        let invalid_fx =
            |reason: String| ErrorBody::new(FX_SEAL_INVALID, format!("fx is not valid: {reason}"));
        let fx = request
            .fx
            .as_ref()
            .map(WorkerFx::parse)
            .transpose()
            .map_err(invalid_fx)?;
        if let Some(fx) = &fx {
            fx.scope(Some(&request.worker), &request.worker)
                .map_err(invalid_fx)?;
        }
        let config_references = request.config_references.unwrap_or_default();
        if config_references.len() > iii_sandbox_contract::MAX_CONFIG_REFERENCES
            || config_references
                .iter()
                .any(|reference| reference.path.len() > iii_sandbox_contract::MAX_CONFIG_PATH)
        {
            return Err(ErrorBody::new(
                FX_SEAL_INVALID,
                format!(
                    "config_references holds at most {} references, each at a path of at most {} \
                     steps",
                    iii_sandbox_contract::MAX_CONFIG_REFERENCES,
                    iii_sandbox_contract::MAX_CONFIG_PATH
                ),
            ));
        }
        let arming = Arming {
            bond: Arc::new(SealBond {
                namespace: request.namespace,
                worker: request.worker,
                seal_id: request.seal_id,
                fx,
                config_name: request.config_name,
                config_references: config_references.into_iter().collect(),
                check: request.check,
                config_override: request.config_override,
            }),
            token_hash: request.token_hash,
            generation: request.generation,
            package: request.package,
        };
        if let Some(not_persisted) =
            self.fx_breach_unwritten_start(&arming.bond.namespace, &arming.bond.worker)
        {
            return Err(not_persisted);
        }
        let bond = arming.bond.clone();
        let (armed, sync) = self.fx_seal.arm(arming, control, Instant::now());
        let outcome = armed.map(|(outcome, deadline)| {
            if let Some(deadline) = deadline {
                self.watch_seal(bond.clone(), deadline);
            }
            outcome
        });
        self.seal_answer(&bond.namespace, &bond.worker, (outcome, sync))
    }

    /// `engine::fx::seal::ready`.
    pub(crate) fn fx_seal_ready(&self, input: Value) -> Result<SealControlResponse, ErrorBody> {
        self.fx_seal.authorize(&input)?;
        let (request, _): (SealReadyRequest, _) = parse(input)?;
        let now = Instant::now();
        let answer =
            self.fx_seal
                .with_binding(&request.namespace, &request.worker, now, |binding| {
                    binding.ready(&request, now)
                });
        // Armed -> Live: the lease is watched from now on.
        if answer.1.is_some()
            && answer
                .0
                .as_ref()
                .is_ok_and(|outcome| outcome.state == SealState::Live)
            && let Some(bond) = self.fx_seal.bond_of(&request.namespace, &request.worker)
        {
            self.watch_seal(bond, now + binding::LEASE);
        }
        let outcome = self.settle(answer)?;
        if let Some((pre, post)) = &outcome.started {
            self.fx_breach_new_package(&request.namespace, &request.worker, pre, post);
        }
        Ok(self.respond(&request.namespace, &request.worker, &outcome))
    }

    /// `engine::fx::seal::events`.
    pub(crate) fn fx_seal_events(&self, input: Value) -> Result<SealControlResponse, ErrorBody> {
        self.fx_seal.authorize(&input)?;
        let (request, control): (SealEventsRequest, _) = parse(input)?;
        let now = Instant::now();
        let answer =
            self.fx_seal
                .with_binding(&request.namespace, &request.worker, now, |binding| {
                    binding.events(&request, control, now)
                });
        let outcome = match self.settle(answer) {
            Ok(outcome) => outcome,
            Err(error) => {
                // A page that does not hold still carries the refusals the adapter saw; those up
                // to the cursor, or recorded by an earlier refused page, are counted already.
                if matches!(error.code.as_str(), FX_SEAL_GAP | FX_SEAL_INVALID)
                    && let Some(breach) = self.fx_seal.refused_breach(
                        &request.namespace,
                        &request.worker,
                        &request.page,
                    )
                {
                    // As for a page that holds: a breach not written answers
                    // FX_BREACH_NOT_PERSISTED, here with why the page was refused.
                    if let Err(not_persisted) =
                        self.fx_breach_intake(&request.namespace, &request.worker, &breach)
                    {
                        return Err(refused_too(not_persisted, &error));
                    }
                }
                if let Some(not_persisted) =
                    self.fx_breach_unwritten(&request.namespace, &request.worker)
                {
                    return Err(refused_too(not_persisted, &error));
                }
                return Err(error);
            }
        };
        if let Some(page) = &outcome.breach {
            self.fx_breach_intake(&request.namespace, &request.worker, page)?;
        }
        if let Some(not_persisted) = self.fx_breach_unwritten(&request.namespace, &request.worker) {
            return Err(not_persisted);
        }
        Ok(self.respond(&request.namespace, &request.worker, &outcome))
    }

    /// `engine::fx::seal::revoke`.
    pub(crate) fn fx_seal_revoke(&self, input: Value) -> Result<SealControlResponse, ErrorBody> {
        self.fx_seal.authorize(&input)?;
        let (request, _): (SealRevokeRequest, _) = parse(input)?;
        let answer = self.fx_seal.with_binding(
            &request.namespace,
            &request.worker,
            Instant::now(),
            |binding| binding.revoke(&request.seal_id, request.reason),
        );
        self.seal_answer(&request.namespace, &request.worker, answer)
    }
}
