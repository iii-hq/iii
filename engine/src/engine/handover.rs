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
//! 1. While it is open, a newcomer that registers the name waits for it, on
//!    any listener, as `worker_name_conflict: wait` makes every newcomer do.
//!    What it registers is queued. It has to be the same principal as the
//!    holder: a client that only knows the name is refused, as always.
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
    time::Duration,
};

use tokio::time::Instant;
use uuid::Uuid;

use super::{Engine, NamespaceState};
use crate::{
    protocol::{ErrorBody, Message},
    worker_connections::WorkerConnection,
    workers::worker::rbac_session::same_principal,
};

/// The name has no live holder to hand over from.
pub const HANDOVER_NO_HOLDER: &str = "HANDOVER_NO_HOLDER";
/// Another handover of the name is open.
pub const HANDOVER_IN_PROGRESS: &str = "HANDOVER_IN_PROGRESS";
/// The handover expired, was cancelled, or never existed.
pub const HANDOVER_NOT_FOUND: &str = "HANDOVER_NOT_FOUND";
/// No replacement was ready to take the name in time.
pub const HANDOVER_TIMEOUT: &str = "HANDOVER_TIMEOUT";

/// How often a completing handover looks again.
const POLL: Duration = Duration::from_millis(20);
/// How long the replacement's queue must stay unchanged once it holds all the
/// old worker serves: its last frames may still be on their way.
const SETTLED: Duration = Duration::from_millis(100);
/// The same for a replacement that queued less than the old worker serves,
/// which is a version that dropped a function or one still starting.
const SETTLED_WITH_LESS: Duration = Duration::from_secs(2);
/// How long applying the replacement's queued registrations may take.
const APPLY_WITHIN: Duration = Duration::from_secs(10);

/// An open handover, keyed by the `(namespace, worker_name)` it moves.
pub(super) struct Handover {
    id: String,
    /// The connection being replaced; the worker's new one when it reattaches.
    pub(super) holder: Uuid,
    /// The connection waiting for the name. The first to ask is the one.
    replacement: Option<Uuid>,
    /// The replacement and how much it had queued when `ready` found it
    /// complete: completing does not wait for it to settle again.
    ready: Option<(Uuid, usize)>,
}

/// What [`Engine::complete_handover`] did.
pub(crate) struct HandedOver {
    pub previous: Uuid,
    pub current: Uuid,
    /// Calls the previous connection had not answered when the drain ended.
    pub unfinished: usize,
}

impl Engine {
    /// Lets the next connection that registers `(namespace, name)` wait for
    /// it, for at most `ttl`. Returns the handover's id and the holder's.
    pub(crate) fn open_handover(
        &self,
        namespace: &str,
        name: &str,
        ttl: Duration,
    ) -> Result<(String, Uuid), ErrorBody> {
        let key = (namespace.to_string(), name.to_string());
        let Some(holder) = self.live_name_holder(&key) else {
            return Err(ErrorBody::new(
                HANDOVER_NO_HOLDER,
                format!("no worker named '{name}' is connected in namespace '{namespace}'"),
            ));
        };
        let id = Uuid::new_v4().to_string();
        match self.handovers.entry(key.clone()) {
            // One whose replacement never came, or is gone, was left behind by a supervisor that
            // died: it gives way.
            dashmap::mapref::entry::Entry::Occupied(mut occupied)
                if !occupied
                    .get()
                    .replacement
                    .is_some_and(|replacement| self.is_live(&replacement)) =>
            {
                occupied.insert(Handover {
                    id: id.clone(),
                    holder: holder.id,
                    replacement: None,
                    ready: None,
                });
            }
            dashmap::mapref::entry::Entry::Occupied(_) => {
                return Err(ErrorBody::new(
                    HANDOVER_IN_PROGRESS,
                    format!("worker '{name}' in namespace '{namespace}' is already being replaced"),
                ));
            }
            dashmap::mapref::entry::Entry::Vacant(vacant) => {
                vacant.insert(Handover {
                    id: id.clone(),
                    holder: holder.id,
                    replacement: None,
                    ready: None,
                });
            }
        }
        let engine = self.clone();
        let expiring = id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            engine.close_handover(&expiring);
        });
        Ok((id, holder.id))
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

    /// Whether `worker_id` is the replacement an open handover of `key` waits
    /// for; the first live connection of the holder's principal to ask becomes
    /// it.
    pub(super) fn joins_handover(&self, key: &(String, String), worker_id: Uuid) -> bool {
        let Some(mut handover) = self.handovers.get_mut(key) else {
            return false;
        };
        let session = |id| {
            let worker = self.worker_registry.get_worker(id)?;
            Some(worker.session)
        };
        // A holder already gone leaves the name to whoever asks for it.
        if let (Some(before), Some(now)) = (session(&handover.holder), session(&worker_id))
            && !same_principal(before.as_deref(), now.as_deref())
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

    /// Waits, within `wait`, until the replacement of handover `id` has queued
    /// what it registers. Nothing moves. Returns the replacement's id.
    pub(crate) async fn handover_ready(&self, id: &str, wait: Duration) -> Result<Uuid, ErrorBody> {
        let (key, replacement) = self.replacement_ready(id, wait).await?;
        let (_, queued) = self.queued_registrations(&replacement);
        if let Some(mut handover) = self.handovers.get_mut(&key)
            && handover.id == id
        {
            handover.ready = Some((replacement.id, queued));
        }
        Ok(replacement.id)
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
        let Some(previous) = self.move_name(&key, id, &replacement)? else {
            // It went away on its own: the name is the replacement's.
            self.worker_names_released.notify_waiters();
            self.registrations_applied(&replacement).await;
            return Ok(HandedOver {
                previous: replacement.id,
                current: replacement.id,
                unfinished: 0,
            });
        };

        tracing::info!(
            namespace = %key.0,
            worker_name = %key.1,
            previous = %previous.id,
            replacement = %replacement.id,
            "Handing the worker name to its replacement"
        );
        self.worker_names_released.notify_waiters();
        self.registrations_applied(&replacement).await;
        // What the replacement no longer registers.
        self.observers
            .handed_over(previous.id, previous.reattach_token, replacement.id);
        self.release_functions(&previous).await;

        let deadline = Instant::now() + drain;
        let unfinished = loop {
            let unfinished = self.running_on(&previous).await;
            if unfinished == 0 || Instant::now() >= deadline {
                break unfinished;
            }
            tokio::time::sleep(POLL).await;
        };
        Ok(HandedOver {
            previous: previous.id,
            current: replacement.id,
            unfinished,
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
        let previous = self
            .live_name_holder(key)
            .filter(|holder| holder.id != replacement.id);
        if let Some(previous) = &previous {
            self.abort_namespace_resolution(previous);
            self.observers.hand_over(previous.id, replacement.id);
            if let Some(mut owner) = self.worker_name_owners.get_mut(key)
                && *owner == previous.id
            {
                *owner = replacement.id;
            }
        }
        open.remove();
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
            let Some((key, replaced, replacement, ready)) = self
                .handovers
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| {
                    let key = entry.key().clone();
                    (key, entry.holder, entry.replacement, entry.ready)
                })
            else {
                return Err(not_found(id));
            };
            let holder = self.live_name_holder(&key);
            // The worker went away on its own, and another has its name.
            if let Some(holder) = &holder
                && holder.id != replaced
            {
                return Ok((key, holder.clone()));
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
            Some(NamespaceState::Pending(queue, _)) => (queued_functions(queue), queue.len()),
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

    /// Waits until what `worker` had queued is registered, or it is gone.
    async fn registrations_applied(&self, worker: &WorkerConnection) {
        let deadline = Instant::now() + APPLY_WITHIN;
        while matches!(
            self.namespace_states.get(&worker.id).as_deref(),
            Some(NamespaceState::Pending(..) | NamespaceState::Draining(..))
        ) && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn is_live(&self, worker_id: &Uuid) -> bool {
        self.worker_registry.workers.contains_key(worker_id)
            && !self.is_connection_tearing_down(worker_id)
    }

    /// The live connection that holds the name `key`.
    fn live_name_holder(&self, key: &(String, String)) -> Option<WorkerConnection> {
        let holder = *self.worker_name_owners.get(key)?;
        self.worker_registry
            .get_worker(&holder)
            .filter(|_| !self.is_connection_tearing_down(&holder))
    }

    /// How many calls `worker` was sent and has not answered. The calls it
    /// made itself are in the same set and do not count.
    async fn running_on(&self, worker: &WorkerConnection) -> usize {
        let calls = worker.invocations.read().await;
        calls
            .iter()
            .filter(|call| {
                self.invocations
                    .caller_of(call)
                    .is_some_and(|caller| caller != Some(worker.id))
            })
            .count()
    }
}

fn queued_functions(queue: &VecDeque<Message>) -> HashSet<String> {
    queue
        .iter()
        .filter_map(|message| match message {
            Message::RegisterFunction { id, .. } => Some(id.clone()),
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
