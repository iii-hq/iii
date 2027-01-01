// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Stopping a live worker and starting another in its place, with nobody refused.
//!
//! A worker that keeps its data in a file, or listens on a port, cannot run twice, so the next one
//! starts when it has stopped (see [`super::handover`] for the others). Its supervisor pauses it
//! first: a call to one of its functions then waits, and the calls that it was running come to
//! their end. A call goes on as soon as another connection registers its function. It is refused
//! as ever when the pause is over and nobody did.
//!
//! The worker's own calls do not wait: one that it was running may need them. Nor does a message for
//! a queue that a call with limits sends: who takes it is decided when it is sent.

use std::{
    collections::HashSet,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use tokio::time::Instant;
use uuid::Uuid;

use super::Engine;
use crate::{
    protocol::ErrorBody, worker_connections::WorkerConnection,
    workers::worker::rbac_session::Session,
};

/// The longest that calls wait, whatever the pause asks for.
const LONGEST: Duration = Duration::from_secs(10 * 60);
/// How long calls still wait for a function that the next worker has not registered, when its
/// supervisor ends the pause: it holds the name before it has registered all it serves.
const SETTLE: Duration = Duration::from_secs(2);
/// How often a pause looks whether the worker has come to its end.
const POLL: Duration = Duration::from_millis(5);

pub(super) struct Pause {
    id: String,
    key: (String, String),
    worker: Uuid,
    /// What it served, by `(namespace, id)`.
    functions: HashSet<(String, String)>,
    ends: tokio::sync::watch::Sender<Instant>,
}

impl Pause {
    fn is_over(&self) -> bool {
        *self.ends.borrow() <= Instant::now()
    }
}

impl Engine {
    /// Makes calls to the worker `(namespace, name)` wait, for at most `time`, and returns when it
    /// has answered those it was running, or after `drain`. Gives how many are left.
    pub(crate) async fn pause_worker(
        &self,
        namespace: &str,
        name: &str,
        time: Duration,
        drain: Duration,
        by: Option<&Session>,
    ) -> Result<(String, Uuid, usize), ErrorBody> {
        self.check_replaces(by, namespace, name)?;
        let key = (namespace.to_string(), name.to_string());
        let Some(worker) = self.live_name_holder(&key) else {
            return Err(super::handover::no_holder(name, namespace));
        };
        if super::handover::is_another(by, &worker) {
            return Err(super::handover::another_principal(name, namespace));
        }
        let until = Instant::now() + time.min(LONGEST);
        let pause = Arc::new(Pause {
            id: Uuid::new_v4().to_string(),
            key: key.clone(),
            worker: worker.id,
            functions: self.functions_of(&worker),
            ends: tokio::sync::watch::channel(until).0,
        });
        let id = pause.id.clone();
        {
            let mut all = self.pauses.write().unwrap_or_else(|e| e.into_inner());
            // One that a supervisor left behind, or that it asks for again.
            all.retain(|open| open.key != key);
            all.push(pause);
            self.pauses_open.store(all.len(), Ordering::SeqCst);
        }
        self.forget_pauses_at(until);
        let ends = Instant::now() + drain;
        let left = loop {
            let left = self.running_on(&worker);
            if left == 0 || Instant::now() >= ends {
                break left;
            }
            tokio::time::sleep(POLL).await;
        };
        Ok((id, worker.id, left))
    }

    fn functions_of(&self, worker: &WorkerConnection) -> HashSet<(String, String)> {
        let owners = self.function_owners.iter();
        let of = owners.filter(|entry| entry.value().0 == worker.id);
        of.map(|entry| entry.key().clone()).collect()
    }

    /// Ends pause `id`: what still waits finds the function or not. When another worker has the
    /// name, it may still be registering, and they wait a moment more. `false` when none is open.
    pub(crate) fn end_pause(&self, id: &str) -> bool {
        let found = {
            let all = self.pauses.read().unwrap_or_else(|e| e.into_inner());
            all.iter().find(|open| open.id == id).cloned()
        };
        let Some(pause) = found.filter(|pause| !pause.is_over()) else {
            return false;
        };
        let holder = self.live_name_holder(&pause.key);
        let replaced = holder.is_some_and(|holder| holder.id != pause.worker);
        let now = Instant::now();
        let ends = if replaced { now + SETTLE } else { now };
        pause.ends.send_modify(|open| *open = ends.min(*open));
        self.forget_pauses_at(ends);
        true
    }

    /// Calls go the short way again when no pause is left.
    fn forget_pauses_at(&self, when: Instant) {
        let engine = self.clone();
        iii_compose_base::task::spawn(async move {
            tokio::time::sleep_until(when).await;
            let mut all = engine.pauses.write().unwrap_or_else(|e| e.into_inner());
            all.retain(|open| !open.is_over());
            engine.pauses_open.store(all.len(), Ordering::SeqCst);
        });
    }

    /// The `(namespace, name)` of the worker that pause `id` is for.
    pub(crate) fn paused_worker(&self, id: &str) -> Option<(String, String)> {
        let all = self.pauses.read().unwrap_or_else(|e| e.into_inner());
        all.iter()
            .find(|open| open.id == id && !open.is_over())
            .map(|open| open.key.clone())
    }

    /// Returns when a call of `caller` to this function can go on. `None`: the engine's own call.
    pub(super) async fn wait_while_paused(
        &self,
        namespace: &str,
        function_id: &str,
        caller: Option<Uuid>,
    ) {
        if self.pauses_open.load(Ordering::SeqCst) == 0 {
            return;
        }
        let key = (namespace.to_string(), function_id.to_string());
        let found = {
            let all = self.pauses.read().unwrap_or_else(|e| e.into_inner());
            all.iter()
                .find(|open| open.functions.contains(&key))
                .cloned()
        };
        let Some(pause) = found.filter(|pause| caller != Some(pause.worker)) else {
            return;
        };
        let mut ends = pause.ends.subscribe();
        loop {
            // Before the look, so that none that comes in between is missed.
            let registered = self.functions.registered.notified();
            tokio::pin!(registered);
            registered.as_mut().enable();
            let owner = self.function_owners.get(&key).map(|owner| owner.0);
            let again = owner.is_some_and(|owner| owner != pause.worker)
                && self.functions.get_handler(namespace, function_id).is_some();
            let until = *ends.borrow_and_update();
            if again || until <= Instant::now() {
                return;
            }
            tokio::select! {
                _ = registered => {}
                _ = ends.changed() => {}
                _ = tokio::time::sleep_until(until) => return,
            }
        }
    }
}
