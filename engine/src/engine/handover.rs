// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Replacing a live worker without a gap (`engine::workers::handover`).
//!
//! A supervisor opens a handover for a worker name, starts the replacement
//! beside the worker that holds the name, and completes the handover:
//!
//! 1. While it is open, the replacement registers the name and waits for it,
//!    on any listener. What it registers is queued. It has to be the same
//!    principal as the holder. Opened with a `replacement` token, only the
//!    newcomer that says it in its `isolation` (`handover:<token>`, what
//!    `III_ISOLATION` sets in every SDK) is the replacement, and only
//!    completing gives it the name, even one that came free; any other is the
//!    worker itself come back, and claims the name as ever.
//! 2. `ready` waits until it has queued them and moves nothing, for a supervisor
//!    that moves several workers only once every replacement is there.
//! 3. Completing moves the name, and the replacement takes over each function
//!    and each observer as its own registration of it is applied: a call or an
//!    event finds one of the two workers, never both and never none. An
//!    observer it takes over is the same one, so the worker that hosts the
//!    observed function hears nothing. What the replacement did not register
//!    again leaves last.
//! 4. The old connection stays open and routes nothing new. The call returns
//!    once the calls it was running are answered, and the supervisor can stop
//!    its process.
//!
//! Nothing changes until step 3: a replacement that never arrives, or fails,
//! leaves the worker as it was.

use std::{
    collections::{HashSet, VecDeque},
    sync::atomic::Ordering,
    time::Duration,
};

use tokio::time::Instant;
use uuid::Uuid;

use super::{Engine, NamespaceState};
use crate::{
    protocol::{ErrorBody, Message},
    worker_connections::WorkerConnection,
    workers::worker::rbac_session::{Session, same_principal},
};

/// The name has no live holder to hand over from.
pub const HANDOVER_NO_HOLDER: &str = "HANDOVER_NO_HOLDER";
/// The name is of a sealed run (`fx.sealed`), which ends before another worker has the name.
pub const HANDOVER_SEALED: &str = "HANDOVER_SEALED";

/// The session of who asks has `rbac`, and the worker is not of its principal.
pub const HANDOVER_OTHER_PRINCIPAL: &str = "HANDOVER_OTHER_PRINCIPAL";
/// Another handover of the name is open.
pub const HANDOVER_IN_PROGRESS: &str = "HANDOVER_IN_PROGRESS";
/// The handover expired, was cancelled, or never existed.
pub const HANDOVER_NOT_FOUND: &str = "HANDOVER_NOT_FOUND";
/// No replacement was ready to take the name in time.
pub const HANDOVER_TIMEOUT: &str = "HANDOVER_TIMEOUT";
/// The replacement left after taking the name and before all it registers applied.
pub const HANDOVER_REPLACEMENT_LOST: &str = "HANDOVER_REPLACEMENT_LOST";

/// The longest that a handover stays open, whatever its `open` asks for.
const LONGEST: Duration = Duration::from_secs(24 * 60 * 60);

/// What precedes the replacement's token in its `isolation`.
pub(crate) const REPLACEMENT_PREFIX: &str = "handover:";

/// How long a completed handover is still told apart from one that never moved.
const REMEMBERED_FOR: Duration = Duration::from_secs(3600);

/// How many replaced connections are told apart from new workers.
const REPLACED_REMEMBERED: usize = 1024;

/// How often a completing handover looks again.
const POLL: Duration = Duration::from_millis(20);
/// How long the replacement's queue must stay unchanged once it holds all the
/// old worker serves: its last frames may still be on their way.
const SETTLED: Duration = Duration::from_millis(100);
/// The same for a replacement that queued less than the old worker serves,
/// which is a version that dropped a function or one still starting.
const SETTLED_WITH_LESS: Duration = Duration::from_secs(2);

/// An open handover, keyed by the `(namespace, worker_name)` it moves.
pub(super) struct Handover {
    id: String,
    /// What the replacement says it is, in its `isolation`. With none, it is
    /// the first newcomer, and it takes a name that comes free.
    token: Option<String>,
    /// The connection being replaced; the worker's new one when it reattaches. `None` while the
    /// name is free: it is then whoever takes it before the replacement.
    pub(super) holder: Option<Uuid>,
    /// The connection waiting for the name. The first to ask is the one.
    replacement: Option<Uuid>,
    /// The replacement and how much it had queued when `ready` found it
    /// complete: completing does not wait for it to settle again.
    ready: Option<(Uuid, usize)>,
    /// Closes it in time. It goes with the handover.
    _ends: Ends,
}

/// The task that closes a handover once its time is over.
struct Ends(tokio::task::AbortHandle);

impl Ends {
    fn after(time: Duration, engine: Engine, handover: String) -> Self {
        let closes = iii_compose_base::task::spawn(async move {
            tokio::time::sleep(time).await;
            engine.close_handover(&handover);
        });
        Self(closes.abort_handle())
    }
}

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What [`Engine::complete_handover`] did.
pub(crate) struct HandedOver {
    pub previous: Uuid,
    pub current: Uuid,
    /// Calls the previous connection had not answered when the drain ended.
    pub unfinished: usize,
    /// Functions the previous connection served and the replacement had not
    /// registered when the previous one stopped serving: nobody serves them.
    /// Empty when the previous one had left: its functions went with it.
    pub left_out: Vec<String>,
}

/// Whether `by`, limited by `rbac`, is another principal than `worker`. Without `rbac` it is a
/// supervisor of every worker.
pub(super) fn is_another(by: Option<&Session>, worker: &WorkerConnection) -> bool {
    by.is_some_and(|by| by.config.rbac.is_some()) && !same_principal(by, worker.session.as_deref())
}

/// Nobody has the name.
pub(super) fn no_holder(name: &str, namespace: &str) -> ErrorBody {
    ErrorBody::new(
        HANDOVER_NO_HOLDER,
        format!("no worker named '{name}' is connected in namespace '{namespace}'"),
    )
}

pub(super) fn another_principal(name: &str, namespace: &str) -> ErrorBody {
    ErrorBody::new(
        HANDOVER_OTHER_PRINCIPAL,
        format!(
            "worker '{name}' in namespace '{namespace}' is of another principal than this \
             connection"
        ),
    )
}

impl Engine {
    /// Lets the connection that says it replaces `(namespace, name)` with
    /// `token` wait for it, for at most `ttl`. Opening again with the same
    /// token renews the handover, its holder gone or not, and its time. Returns the
    /// handover's id and the holder's. `by` is the session of who asks. With `allow_free`
    /// it opens for a name that nobody holds too: only with a token, and not for a session with
    /// limits, which has no worker there to speak for.
    pub(crate) fn open_handover(
        &self,
        namespace: &str,
        name: &str,
        token: Option<&str>,
        ttl: Duration,
        by: Option<&Session>,
        allow_free: bool,
    ) -> Result<(String, Option<Uuid>), ErrorBody> {
        self.check_replaces(by, namespace, name)?;
        let key = (namespace.to_string(), name.to_string());
        let holder = self.live_name_holder(&key);
        if holder.as_ref().is_some_and(|holder| is_another(by, holder)) {
            return Err(another_principal(name, namespace));
        }
        // Asked of who holds the name now, so a renewed handover is refused too.
        if let Some(holder) = &holder {
            self.check_no_seal(&key, holder)?;
        }
        let holder = holder.map(|holder| holder.id);
        let id = Uuid::new_v4().to_string();
        let ends = Ends::after(ttl.min(LONGEST), self.clone(), id.clone());
        let fresh = |holder, ends| Handover {
            id: id.clone(),
            token: token.map(str::to_string),
            holder,
            replacement: None,
            ready: None,
            _ends: ends,
        };
        let allow_free =
            allow_free && token.is_some() && by.is_none_or(|by| by.config.rbac.is_none());
        let checked = |holder: Option<Uuid>| {
            if holder.is_some() || allow_free {
                return Ok(holder);
            }
            Err(no_holder(name, namespace))
        };
        let holder = match self.handovers.entry(key.clone()) {
            dashmap::mapref::entry::Entry::Occupied(mut occupied)
                if token.is_some() && occupied.get().token.as_deref() == token =>
            {
                let open = occupied.get_mut();
                open.id = id.clone();
                open._ends = ends;
                open.holder
            }
            // One whose replacement never came, or is gone, was left behind by a supervisor that
            // died: it gives way.
            dashmap::mapref::entry::Entry::Occupied(mut occupied)
                if !occupied
                    .get()
                    .replacement
                    .is_some_and(|replacement| self.is_live(&replacement)) =>
            {
                let holder = checked(holder)?;
                occupied.insert(fresh(holder, ends));
                holder
            }
            dashmap::mapref::entry::Entry::Occupied(_) => {
                return Err(ErrorBody::new(
                    HANDOVER_IN_PROGRESS,
                    format!("worker '{name}' in namespace '{namespace}' is already being replaced"),
                ));
            }
            dashmap::mapref::entry::Entry::Vacant(vacant) => {
                let holder = checked(holder)?;
                vacant.insert(fresh(holder, ends));
                holder
            }
        };
        Ok((id, holder))
    }

    /// Refuses to replace `holder` when it is a sealed run, or an adapter that may have one. No
    /// second process shares its seal, and one without the seal is another principal; and another
    /// adapter knows nothing of the run.
    fn check_no_seal(
        &self,
        (namespace, name): &(String, String),
        holder: &WorkerConnection,
    ) -> Result<(), ErrorBody> {
        let why = if holder.fx_seal.is_some() {
            "is a sealed run: stop it"
        } else if self.may_host_sealed_run(holder.id) {
            "is an adapter, and a sealed run goes on: stop both"
        } else {
            return Ok(());
        };
        Err(ErrorBody::new(
            HANDOVER_SEALED,
            format!(
                "worker '{name}' in namespace '{namespace}' {why} before its replacement starts"
            ),
        ))
    }

    /// Refuses `by` the open handover `id` between workers of another principal.
    pub(crate) fn check_handover_principal(
        &self,
        id: &str,
        by: Option<&Session>,
    ) -> Result<(), ErrorBody> {
        let Some((key, workers)) = self
            .handovers
            .iter()
            .find(|open| open.id == id)
            .map(|open| {
                let workers = [open.holder, open.replacement];
                (open.key().clone(), workers)
            })
        else {
            return match self.paused_worker(id) {
                Some((namespace, name)) => self.check_replaces(by, &namespace, &name),
                None => Ok(()),
            };
        };
        self.check_replaces(by, &key.0, &key.1)?;
        let mut workers = workers
            .into_iter()
            .flatten()
            .filter_map(|worker| self.worker_registry.get_worker(&worker));
        if workers.any(|worker| is_another(by, &worker)) {
            return Err(another_principal(&key.1, &key.0));
        }
        Ok(())
    }

    /// The namespace of handover `id`, while it is open.
    pub(crate) fn handover_namespace(&self, id: &str) -> Option<String> {
        self.handovers
            .iter()
            .find(|open| open.id == id)
            .map(|open| open.key().0.clone())
            .or_else(|| self.paused_worker(id).map(|(namespace, _)| namespace))
    }

    /// Ends handover `id` with nothing moved. A replacement waiting only
    /// because of it is refused the name. `false` when it was not open.
    pub(crate) fn close_handover(&self, id: &str) -> bool {
        let mut closed = false;
        self.handovers.retain(|_, handover| {
            let close = handover.id == id;
            closed |= close;
            !close
        });
        if closed {
            self.worker_names_released.notify_waiters();
        }
        closed
    }

    /// Whether an open handover of `key` is for the replacement `token`.
    pub(super) fn awaits_replacement(&self, key: &(String, String), token: &str) -> bool {
        self.handovers
            .get(key)
            .is_some_and(|open| open.token.as_deref() == Some(token))
    }

    /// Makes `worker_id` the replacement of the open handover of `key`, if it
    /// is for `token` or has none: one live connection, of the holder's
    /// principal.
    pub(super) fn joins_handover(
        &self,
        key: &(String, String),
        worker_id: Uuid,
        token: Option<&str>,
    ) -> bool {
        let Some(mut handover) = self.handovers.get_mut(key) else {
            return false;
        };
        let session = |id: &Uuid| {
            let worker = self.worker_registry.get_worker(id)?;
            Some(worker.session)
        };
        // A holder already gone leaves nothing to compare with.
        if handover
            .token
            .as_deref()
            .is_some_and(|open| Some(open) != token)
            || matches!(
                (handover.holder.as_ref().and_then(session), session(&worker_id)),
                (Some(before), Some(now)) if !same_principal(before.as_deref(), now.as_deref())
            )
        {
            return false;
        }
        match handover.replacement {
            Some(current) if current != worker_id && self.is_live(&current) => false,
            _ => {
                handover.replacement = Some(worker_id);
                true
            }
        }
    }

    /// Whether `worker_id` is the replacement an open handover of `key` waits for.
    pub(super) fn is_replacement(&self, key: &(String, String), worker_id: Uuid) -> bool {
        self.handovers
            .get(key)
            .is_some_and(|open| open.replacement == Some(worker_id))
    }

    /// Whether the connection `worker_id` had its name taken by a replacement.
    pub(super) fn was_replaced(&self, worker_id: &Uuid) -> bool {
        self.replaced().iter().any(|(id, _)| id == worker_id)
    }

    /// Whether the replaced connection `worker_id` had this reattach token: only who it was sent
    /// to is that worker again.
    pub(super) fn is_token_of_replaced(&self, worker_id: &Uuid, token: Option<&str>) -> bool {
        let of_it = self
            .replaced()
            .iter()
            .find(|(id, _)| id == worker_id)
            .copied();
        of_it.is_some_and(|(_, of_it)| token == Some(of_it.to_string().as_str()))
    }

    /// Ids of replaced connections, each once, with their reattach tokens. The oldest is
    /// forgotten: nothing says a worker is gone for good.
    pub(super) fn remember_replaced(&self, worker: &WorkerConnection) {
        let mut replaced = self.replaced();
        if replaced.iter().any(|(id, _)| *id == worker.id) {
            return;
        }
        if replaced.len() >= REPLACED_REMEMBERED {
            replaced.pop_front();
        }
        replaced.push_back((worker.id, worker.reattach_token));
    }

    fn replaced(&self) -> std::sync::MutexGuard<'_, VecDeque<(Uuid, Uuid)>> {
        self.replaced_workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether `worker_id` waits for a name an open handover will give it.
    pub(super) fn replaces_a_worker(&self, worker_id: Uuid) -> bool {
        !self.handovers.is_empty()
            && self
                .handovers
                .iter()
                .any(|open| open.replacement == Some(worker_id))
    }

    /// Whether handover `id` moved its name, in the last hour.
    pub(crate) fn handover_completed(&self, id: &str) -> bool {
        self.completed_handovers.contains(id)
    }

    /// The functions that the replacement of handover `id`, not moved yet, registers and that a
    /// third worker serves: `(function, worker)`.
    pub(crate) fn contested_functions(&self, id: &str) -> Vec<(String, Option<String>)> {
        let Some((namespace, holder, replacement)) = self
            .handovers
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| (entry.key().0.clone(), entry.holder, entry.replacement))
        else {
            return Vec::new();
        };
        let Some(replacement) =
            replacement.and_then(|worker| self.worker_registry.get_worker(&worker))
        else {
            return Vec::new();
        };
        let mut contested: Vec<_> = self
            .queued_registrations(&replacement)
            .0
            .into_iter()
            .filter_map(|function| {
                let key = (namespace.clone(), function.clone());
                let owner = self.function_owners.get(&key)?.0;
                (Some(owner) != holder && owner != replacement.id && self.is_live(&owner))
                    .then(|| (function, self.worker_registry.get_worker_name(&owner)))
            })
            .collect();
        contested.sort();
        contested
    }

    /// iii fx: the names of the effect sets that connection `worker_id` registered with.
    pub(crate) fn worker_effect_set_names(&self, worker_id: &Uuid) -> Vec<String> {
        self.worker_registry
            .get_worker(worker_id)
            .and_then(|worker| Some(worker.fx?.effect_set_names()))
            .unwrap_or_default()
    }

    /// Waits, within `wait`, until the replacement of handover `id` has queued
    /// what it registers. Nothing moves. Returns the replacement's id and the
    /// functions it queued.
    pub(crate) async fn handover_ready(
        &self,
        id: &str,
        wait: Duration,
    ) -> Result<(Uuid, Vec<String>), ErrorBody> {
        let (key, replacement) = self.replacement_ready(id, wait).await?;
        let (functions, queued) = self.queued_registrations(&replacement);
        if let Some(mut handover) = self.handovers.get_mut(&key)
            && handover.id == id
        {
            handover.ready = Some((replacement.id, queued));
        }
        let mut functions: Vec<_> = functions.into_iter().collect();
        functions.sort();
        Ok((replacement.id, functions))
    }

    /// Moves the name to the replacement once it has queued what it registers
    /// (within `wait`), then lets the previous connection finish the calls it
    /// is running (within `drain`).
    pub(crate) async fn complete_handover(
        &self,
        id: &str,
        wait: Duration,
        drain: Duration,
    ) -> Result<HandedOver, ErrorBody> {
        let (key, replacement) = self.replacement_ready(id, wait).await?;
        // A run can have started since `open`.
        if let Some(holder) = self.live_name_holder(&key)
            && holder.id != replacement.id
        {
            self.check_no_seal(&key, &holder)?;
        }
        let Some(previous) = self.move_name(&key, id, &replacement)? else {
            // It went away on its own: the name is the replacement's.
            self.worker_names_released.notify_waiters();
            self.registrations_applied(&key, &replacement).await?;
            return Ok(HandedOver {
                previous: replacement.id,
                current: replacement.id,
                unfinished: 0,
                left_out: Vec::new(),
            });
        };

        tracing::info!(
            namespace = %key.0,
            worker_name = %key.1,
            previous = %previous.id,
            replacement = %replacement.id,
            "Handing the worker name to its replacement"
        );
        previous.replaced.store(true, Ordering::SeqCst);
        self.remember_replaced(&previous);
        replacement.took_over.store(true, Ordering::SeqCst);
        self.worker_names_released.notify_waiters();
        self.registrations_applied(&key, &replacement).await?;
        // What the replacement no longer registers.
        self.observers
            .handed_over(previous.id, previous.reattach_token, replacement.id);
        let mut left_out = self.release_functions(&previous).await;
        left_out.sort();
        if !left_out.is_empty() {
            tracing::warn!(
                namespace = %key.0,
                worker_name = %key.1,
                functions = ?left_out,
                "The replacement did not register functions the worker it replaced served"
            );
        }

        let deadline = Instant::now() + drain;
        let unfinished = loop {
            let unfinished = self.running_on(&previous);
            if unfinished == 0 || Instant::now() >= deadline {
                break unfinished;
            }
            tokio::time::sleep(POLL).await;
        };
        Ok(HandedOver {
            previous: previous.id,
            current: replacement.id,
            unfinished,
            left_out,
        })
    }

    /// Closes handover `id` and gives its name to `replacement`, in one step
    /// for whoever asks for the name: the replacement finds the handover open
    /// or the name its own. Returns the connection that held the name, if one
    /// still did. A handover that closed meanwhile moves nothing.
    ///
    /// From here the previous connection registers nothing more, and each
    /// function and observer it has is taken over by the registration that
    /// replaces it: a call or an event always finds one of the two.
    fn move_name(
        &self,
        key: &(String, String),
        id: &str,
        replacement: &WorkerConnection,
    ) -> Result<Option<WorkerConnection>, ErrorBody> {
        let dashmap::mapref::entry::Entry::Occupied(open) = self.handovers.entry(key.clone())
        else {
            return Err(not_found(id));
        };
        if open.get().id != id {
            return Err(not_found(id));
        }
        // One entry for the read and the write: nobody claims the name in between.
        let mut owner = self
            .worker_name_owners
            .entry(key.clone())
            .or_insert(replacement.id);
        let previous = (*owner != replacement.id && !self.is_connection_tearing_down(&owner))
            .then(|| self.worker_registry.get_worker(&owner))
            .flatten();
        // Not always the one the replacement was compared with as it joined: that one may have
        // left, and another principal taken the free name.
        if previous.as_ref().is_some_and(|previous| {
            !same_principal(previous.session.as_deref(), replacement.session.as_deref())
        }) {
            return Err(ErrorBody::new(
                "FORBIDDEN",
                format!(
                    "another principal's worker holds the name '{}' in namespace '{}' now",
                    key.1, key.0
                ),
            ));
        }
        *owner = replacement.id;
        drop(owner);
        if let Some(previous) = &previous {
            self.abort_namespace_resolution(previous);
            self.observers.hand_over(previous.id, replacement.id);
        }
        open.remove();
        let (completed, id) = (self.completed_handovers.clone(), id.to_string());
        completed.insert(id.clone());
        iii_compose_base::task::spawn(async move {
            tokio::time::sleep(REMEMBERED_FOR).await;
            completed.remove(&id);
        });
        Ok(previous)
    }

    /// Waits for the replacement of handover `id` to have queued its
    /// registrations. The handover stays open when it does not in `wait`: its
    /// supervisor cancels it, and learns from that that nothing moved.
    async fn replacement_ready(
        &self,
        id: &str,
        wait: Duration,
    ) -> Result<((String, String), WorkerConnection), ErrorBody> {
        let deadline = Instant::now() + wait;
        let mut seen = (Uuid::nil(), 0, Instant::now());
        loop {
            let Some((key, replaced, replacement, ready, untold)) = self
                .handovers
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| {
                    let key = entry.key().clone();
                    let (holder, untold) = (entry.holder, entry.token.is_none());
                    (key, holder, entry.replacement, entry.ready, untold)
                })
            else {
                return Err(not_found(id));
            };
            let holder = self.live_name_holder(&key);
            // With no token, the newcomer that took a name come free is the replacement, whether
            // it was waiting for it or found it so.
            if let Some(holder) = &holder
                && (replacement == Some(holder.id)
                    || (untold && replacement.is_none() && Some(holder.id) != replaced))
            {
                return Ok((key, holder.clone()));
            }
            // The worker went away and came back, or was restarted: that one is the holder now.
            if let Some(holder) = &holder
                && Some(holder.id) != replaced
                && let Some(mut open) = self.handovers.get_mut(&key)
                && open.id == id
            {
                open.holder = Some(holder.id);
            }
            if let Some(replacement) =
                replacement.and_then(|worker| self.worker_registry.get_worker(&worker))
            {
                let (functions, queued) = self.queued_registrations(&replacement);
                if (seen.0, seen.1) != (replacement.id, queued) {
                    seen = (replacement.id, queued, Instant::now());
                }
                let settled = match holder {
                    Some(holder) => self.settles_after(&holder, &functions, queued).await,
                    None => Some(SETTLED),
                };
                if ready == Some((replacement.id, queued))
                    || settled.is_some_and(|settled| seen.2.elapsed() >= settled)
                {
                    return Ok((key, replacement));
                }
            }
            if Instant::now() >= deadline {
                return Err(ErrorBody::new(
                    HANDOVER_TIMEOUT,
                    format!(
                        "no replacement for worker '{}' in namespace '{}' was ready within {} s",
                        key.1,
                        key.0,
                        wait.as_secs()
                    ),
                ));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// The functions a connection waiting for its name has queued, and how
    /// many registrations it queued in all.
    fn queued_registrations(&self, worker: &WorkerConnection) -> (HashSet<String>, usize) {
        match self.namespace_states.get(&worker.id).as_deref() {
            Some(NamespaceState::Pending(queue, _)) => {
                (queued_functions(worker, queue), queue.len())
            }
            _ => Default::default(),
        }
    }

    /// How long the queue of `holder`'s replacement, `queued` registrations of
    /// which `functions` are functions, must stay unchanged to be all it
    /// registers. `None` while it is empty and `holder` serves something: the
    /// replacement is still starting, however long that takes.
    async fn settles_after(
        &self,
        holder: &WorkerConnection,
        functions: &HashSet<String>,
        queued: usize,
    ) -> Option<Duration> {
        let mut served = holder.get_regular_function_ids().await;
        served.extend(holder.get_external_function_ids().await);
        let observed = self.observers.created_by(holder.id).len();
        if queued == 0 && served.len() + observed > 0 {
            return None;
        }
        let as_much = served.iter().all(|id| functions.contains(id))
            && queued.saturating_sub(functions.len()) >= observed;
        Some(if as_much { SETTLED } else { SETTLED_WITH_LESS })
    }

    /// Waits until what `worker` had queued is registered. An error when it left first:
    /// what it did not register is still the previous worker's to serve. With no
    /// deadline: what has not applied still has only the previous worker to serve it,
    /// and a caller that gives up stops the replacement, which ends the wait.
    async fn registrations_applied(
        &self,
        key: &(String, String),
        worker: &WorkerConnection,
    ) -> Result<(), ErrorBody> {
        while matches!(
            self.namespace_states.get(&worker.id).as_deref(),
            Some(NamespaceState::Pending(..) | NamespaceState::Draining(..))
        ) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // Teardown leaves those states too, having applied nothing more.
        if self.is_live(&worker.id) {
            return Ok(());
        }
        Err(ErrorBody::new(
            HANDOVER_REPLACEMENT_LOST,
            format!(
                "the replacement for worker '{}' in namespace '{}' left while it registered",
                key.1, key.0
            ),
        ))
    }

    fn is_live(&self, worker_id: &Uuid) -> bool {
        self.worker_registry.workers.contains_key(worker_id)
            && !self.is_connection_tearing_down(worker_id)
    }

    /// The connection that has the worker name `name` in `namespace` and registered with it.
    pub(crate) fn worker_name_holder(&self, namespace: &str, name: &str) -> Option<Uuid> {
        let key = (namespace.to_string(), name.to_string());
        let holder = self.live_name_holder(&key)?.id;
        let named = self.worker_registry.get_worker_name(&holder);
        (named.as_deref() == Some(name)).then_some(holder)
    }

    /// The live connection that holds the name `key`.
    pub(super) fn live_name_holder(&self, key: &(String, String)) -> Option<WorkerConnection> {
        let holder = *self.worker_name_owners.get(key)?;
        self.worker_registry
            .get_worker(&holder)
            .filter(|_| !self.is_connection_tearing_down(&holder))
    }

    /// How many calls `worker` was sent, or is about to be once its queue has
    /// room, and has not answered. The calls it
    /// made itself are in the same set and do not count, those to its own
    /// functions included: one of them may be what asked for this handover,
    /// which would then wait on itself.
    pub(super) fn running_on(&self, worker: &WorkerConnection) -> usize {
        // The lock first: a call goes from one count to the other under it.
        let _calls = worker.invocations.lock();
        let queueing = worker
            .calls_queueing
            .load(std::sync::atomic::Ordering::SeqCst);
        let sent: Vec<Uuid> = worker.executions.lock().keys().copied().collect();
        let sent = sent
            .iter()
            .filter(|call| {
                self.invocations
                    .caller_of(call)
                    .is_some_and(|caller| caller != Some(worker.id))
            })
            .count();
        queueing + sent
    }
}

/// By the ids they get once they apply: with the prefix of the connection's session.
fn queued_functions(worker: &WorkerConnection, queue: &VecDeque<Message>) -> HashSet<String> {
    queue
        .iter()
        .filter_map(|message| match message {
            Message::RegisterFunction { id, .. } => {
                Some(super::resolve_registration_id(worker, id))
            }
            _ => None,
        })
        .collect()
}

pub(crate) fn not_found(id: &str) -> ErrorBody {
    ErrorBody::new(
        HANDOVER_NOT_FOUND,
        format!("handover {id} is not open: it expired, was cancelled, or already completed"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::function::FunctionHandler;

    /// A call that waits for room in the worker's queue is one the worker still has to answer.
    #[tokio::test]
    async fn a_call_waiting_for_the_queue_counts_as_running() {
        let engine = Engine::new();
        let (queue, _reader) = tokio::sync::mpsc::channel(1);
        let worker = WorkerConnection::new(queue);
        let call = |worker: WorkerConnection| async move {
            let id = Some(Uuid::new_v4());
            let sent = worker.handle_function(id, "svc::run".into(), serde_json::json!({}), None);
            sent.await;
        };
        call(worker.clone()).await;
        assert_eq!(engine.running_on(&worker), 0, "not one it answers for");
        let waiting = tokio::spawn(call(worker.clone()));
        while engine.running_on(&worker) == 0 {
            tokio::task::yield_now().await;
        }
        waiting.abort();
        let _ = waiting.await;
        assert_eq!(engine.running_on(&worker), 0, "given up");
    }
}
