// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The replicas of a function: the connections of one worker
//! (`worker_name_conflict: share`) that registered it. A call goes to the
//! replica with the fewest calls in flight; one queued for a replica is never
//! sent to another.

use std::{
    pin::Pin,
    sync::{
        Arc, RwLock, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};

use futures::{Future, StreamExt, stream::FuturesUnordered};
use serde_json::Value;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    WorkerConnection,
    traits::{Input, NotSent, invocation_context},
};
use crate::{
    engine::Outbound,
    function::{FunctionHandler, FunctionResult},
    invocation::encoded::EncodedJson,
    observer::{InvocationCtx, ObserverRegistry},
    protocol::ErrorBody,
};

type Invoked<'a> =
    Pin<Box<dyn Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send + 'a>>;

/// How a replica of `set` is offered a call.
pub(crate) struct Admission<'a> {
    pub set: &'a ReplicaSet,
    /// Room kept for the call in the replica's queue. Without it, the
    /// replica takes the call only when it has room now.
    pub room: Option<mpsc::Permit<'a, Outbound>>,
    /// Takes the call while drained: no other replica did.
    pub drained: bool,
}

/// The connections that host one function, in the order they joined.
pub(crate) struct ReplicaSet {
    /// The function's `(namespace, function_id)`.
    key: (String, String),
    members: RwLock<Vec<WorkerConnection>>,
    /// Where the turn among equally loaded replicas starts next.
    cursor: AtomicUsize,
    /// Who owns the observer an activation comes through (see
    /// [`Self::candidates`]).
    observers: Weak<ObserverRegistry>,
}

impl ReplicaSet {
    pub fn new(
        key: (String, String),
        members: Vec<WorkerConnection>,
        observers: Weak<ObserverRegistry>,
    ) -> Self {
        Self {
            key,
            members: RwLock::new(members),
            cursor: AtomicUsize::new(0),
            observers,
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<WorkerConnection>> {
        self.members.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<WorkerConnection>> {
        self.members.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds `worker`; `false` when it is already a replica.
    pub fn add(&self, worker: WorkerConnection) -> bool {
        let mut members = self.write();
        if members.iter().any(|m| m.id == worker.id) {
            return false;
        }
        members.push(worker);
        true
    }

    /// Takes `id` out; `false` when it was not a replica.
    pub fn remove(&self, id: &Uuid) -> bool {
        let mut members = self.write();
        let before = members.len();
        members.retain(|m| m.id != *id);
        members.len() != before
    }

    /// The replicas, held still while `id` sends a call, when `id` is one
    /// of them: [`Self::remove`] waits for the send.
    pub(crate) fn while_member(
        &self,
        id: &Uuid,
    ) -> Option<std::sync::RwLockReadGuard<'_, Vec<WorkerConnection>>> {
        let members = self.read();
        members.iter().any(|m| m.id == *id).then_some(members)
    }

    pub fn contains(&self, id: &Uuid) -> bool {
        self.read().iter().any(|m| m.id == *id)
    }

    pub fn len(&self) -> usize {
        self.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    pub fn members(&self) -> Vec<WorkerConnection> {
        self.read().clone()
    }

    /// The replicas to try for one call, in order, by group: the fewest calls
    /// in flight first within one, equals taking turns. An observer's activation (or a call
    /// through it) prefers the replicas that own the observer, so an observer
    /// each replica made for itself (an engine-hosted source) reaches that
    /// replica, and one the replicas share reaches the least loaded of them;
    /// the other replicas come after, should none of those take it, and the
    /// drained ones last.
    fn candidates(&self, preferred: &[Uuid]) -> Vec<Candidate> {
        let members = self.read();
        let count = members.len();
        if count == 0 {
            return Vec::new();
        }
        let start = self.cursor.fetch_add(1, Ordering::Relaxed) % count;
        // A closing replica stays in the list: it refuses the call before
        // queuing it (`try_invoke`), and the next one is tried.
        let mut order: Vec<(bool, bool, usize, usize, &WorkerConnection)> = members
            .iter()
            .enumerate()
            .map(|(index, m)| {
                (
                    m.is_draining(),
                    !preferred.contains(&m.id),
                    m.executing_count(),
                    (index + count - start) % count,
                    m,
                )
            })
            .collect();
        order.sort_by_key(|(draining, other, load, turn, _)| (*draining, *other, *load, *turn));
        order
            .into_iter()
            .map(|(drained, other, _, _, m)| Candidate {
                replica: m.clone(),
                drained,
                other,
            })
            .collect()
    }

    /// The connections that own the observer the running invocation is an
    /// activation of (or a call through), if any. Otherwise, for a function
    /// with active observers whose replicas say how its calls are delivered
    /// (`observe.v2`), the replica that hosts its observers: the others know
    /// of none, and with a match or deliver hook their answer would deliver
    /// the call to none. When that replica registered the function saying
    /// it has neither hook (`delivery_hooks: false`), the call goes to any
    /// replica with `observe.v2` that said the same: one that said it has a
    /// hook, or said nothing, gets none.
    fn preferred(&self) -> Vec<Uuid> {
        let Some(registry) = self.observers.upgrade() else {
            return Vec::new();
        };
        match InvocationCtx::current()
            .and_then(|ctx| ctx.activation.as_ref().map(|a| a.observer_id.clone()))
        {
            Some(observer_id) => registry.owning_connections(&observer_id),
            None => match registry.delivering_host(&self.key) {
                Some(host) => {
                    let hookless = |m: &WorkerConnection| {
                        m.features.observe_v2() && m.has_no_delivery_hooks(&self.key.1)
                    };
                    let members = self.read();
                    if members.iter().any(|m| m.id == host && hookless(m)) {
                        members
                            .iter()
                            .filter(|m| hookless(m))
                            .map(|m| m.id)
                            .collect()
                    } else {
                        vec![host]
                    }
                }
                None => Vec::new(),
            },
        }
    }
}

/// A replica to try for one call (see [`ReplicaSet::candidates`]).
struct Candidate {
    replica: WorkerConnection,
    /// `engine::workers::drain` drained it.
    drained: bool,
    /// Not among the replicas the call prefers.
    other: bool,
}

/// `candidates` by group: a call goes to the next group only when no replica
/// of the one before takes it.
fn groups(candidates: &[Candidate]) -> Vec<&[Candidate]> {
    candidates
        .chunk_by(|a, b| (a.drained, a.other) == (b.drained, b.other))
        .collect()
}

/// The first of `replicas` to have room in its queue, and that room; `None`
/// once every one of them closed.
async fn first_room<'a>(
    replicas: &[&'a WorkerConnection],
) -> Option<(usize, mpsc::Permit<'a, Outbound>)> {
    let mut rooms = FuturesUnordered::new();
    for (at, replica) in replicas.iter().enumerate() {
        rooms.push(room_of(at, replica));
    }
    while let Some(room) = rooms.next().await {
        if room.is_some() {
            return room;
        }
    }
    None
}

async fn room_of(
    at: usize,
    replica: &WorkerConnection,
) -> Option<(usize, mpsc::Permit<'_, Outbound>)> {
    let mut closed = replica.cleanup_done.subscribe();
    tokio::select! {
        biased;
        _ = closed.wait_for(|done| *done) => None,
        room = replica.channel.reserve() => Some((at, room.ok()?)),
    }
}

/// A call no replica took yet.
struct Unsent<'a> {
    set: &'a ReplicaSet,
    invocation_id: Option<Uuid>,
    function_id: String,
    otel_context: opentelemetry::Context,
    /// `None` once sent.
    payload: Option<(Input, Option<Arc<Value>>)>,
    /// Why the last replica did not take it.
    refused: Option<ErrorBody>,
}

impl Unsent<'_> {
    /// Offers the call to `replica`: its result, or `None` when it was not
    /// queued there.
    async fn offer(
        &mut self,
        replica: &WorkerConnection,
        room: Option<mpsc::Permit<'_, Outbound>>,
        drained: bool,
    ) -> Option<FunctionResult<Option<Value>, ErrorBody>> {
        let (input, metadata) = self.payload.take()?;
        let admission = Admission {
            set: self.set,
            room,
            drained,
        };
        match replica
            .try_invoke(
                self.invocation_id,
                self.function_id.clone(),
                input,
                metadata,
                self.otel_context.clone(),
                Some(admission),
            )
            .await
        {
            Ok(result) => Some(result),
            Err(NotSent {
                input,
                metadata,
                error,
            }) => {
                self.payload = Some((input, metadata));
                self.refused = Some(error);
                None
            }
        }
    }

    /// Offers the call to `group`: to the first of them with room now, or,
    /// when none has, to the first to have it.
    async fn offer_group(
        &mut self,
        group: &[Candidate],
        drained: bool,
    ) -> Option<FunctionResult<Option<Value>, ErrorBody>> {
        for candidate in group {
            let result = self.offer(&candidate.replica, None, drained).await;
            if result.is_some() {
                return result;
            }
        }
        let mut left: Vec<&WorkerConnection> = group.iter().map(|c| &c.replica).collect();
        while let Some((at, room)) = first_room(&left).await {
            let result = self.offer(left[at], Some(room), drained).await;
            if result.is_some() {
                return result;
            }
            left.remove(at);
        }
        None
    }
}

/// The handler a replicated function is registered with.
pub(crate) struct ReplicaRouter(pub Arc<ReplicaSet>);

impl ReplicaRouter {
    fn route<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: Input,
        metadata: Option<Arc<Value>>,
    ) -> Invoked<'a> {
        let mut call = Unsent {
            set: &self.0,
            invocation_id,
            function_id,
            otel_context: invocation_context(),
            payload: Some((input, metadata)),
            refused: None,
        };
        let mut chosen = self.0.candidates(&self.0.preferred());
        chosen.retain(|candidate| !candidate.drained);
        Box::pin(async move {
            for group in groups(&chosen) {
                if let Some(result) = call.offer_group(group, false).await {
                    return result;
                }
            }
            // Each of those closed, or was drained since: the replicas as
            // they are now, a drained one if no other takes it.
            let left = self.0.candidates(&self.0.preferred());
            for group in groups(&left) {
                if let Some(result) = call.offer_group(group, true).await {
                    return result;
                }
            }
            FunctionResult::Failure(call.refused.unwrap_or_else(|| ErrorBody {
                code: "invocation_stopped".into(),
                message: "Invocation stopped: no replica of the function is connected".into(),
                stacktrace: None,
            }))
        })
    }
}

impl FunctionHandler for ReplicaRouter {
    fn handle_function<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: Value,
        metadata: Option<Arc<Value>>,
    ) -> Invoked<'a> {
        self.route(invocation_id, function_id, Input::Value(input), metadata)
    }

    fn takes_encoded(&self) -> bool {
        true
    }

    fn handle_encoded<'a>(
        &'a self,
        invocation_id: Option<Uuid>,
        function_id: String,
        input: EncodedJson,
        metadata: Option<Arc<Value>>,
    ) -> Invoked<'a> {
        self.route(invocation_id, function_id, Input::Encoded(input), metadata)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn replica() -> (WorkerConnection, mpsc::Receiver<Outbound>) {
        let (tx, rx) = mpsc::channel(16);
        (WorkerConnection::new(tx), rx)
    }

    fn set(members: &[&WorkerConnection]) -> Arc<ReplicaSet> {
        Arc::new(ReplicaSet::new(
            ("default".into(), "test::fn".into()),
            members.iter().map(|m| (*m).clone()).collect(),
            Weak::new(),
        ))
    }

    async fn call(router: &ReplicaRouter) -> FunctionResult<Option<Value>, ErrorBody> {
        router
            .handle_function(Some(Uuid::new_v4()), "fn".into(), json!({}), None)
            .await
    }

    /// A replica that leaves while a call to it is on its way (the
    /// unregister of a drain) does not get it after what the engine sends
    /// it next (the answer to the drain's call): the call goes to another
    /// replica, or ahead of that answer.
    #[tokio::test]
    async fn a_call_never_reaches_a_replica_after_it_left() {
        let (a, mut rx_a) = replica();
        let (b, mut rx_b) = replica();
        let replicas = set(&[&a, &b]);
        let router = Arc::new(ReplicaRouter(Arc::clone(&replicas)));
        // `b` is busier: the call is for `a`. Hold it between its pick and
        // its send.
        b.remember_executing(Uuid::new_v4());
        let held = a.invocations.write().await;
        let call = {
            let router = Arc::clone(&router);
            tokio::spawn(async move { call(&router).await })
        };
        while a.executing_count() == 0 {
            tokio::task::yield_now().await;
        }
        // `a` leaves, and the engine answers its next call.
        assert!(replicas.remove(&a.id));
        a.channel
            .send(Outbound::Protocol(crate::protocol::Message::Pong))
            .await
            .unwrap();
        drop(held);
        assert!(matches!(call.await.unwrap(), FunctionResult::Deferred));
        assert!(matches!(
            rx_a.try_recv(),
            Ok(Outbound::Protocol(crate::protocol::Message::Pong))
        ));
        assert!(
            rx_a.try_recv().is_err(),
            "the call reached `a` after it left"
        );
        assert!(rx_b.try_recv().is_ok(), "the call went nowhere");
    }

    /// A replica leaving while a call is being sent to it waits for the
    /// send: [`ReplicaSet::remove`] blocks on [`ReplicaSet::while_member`],
    /// and after it the replica sends nothing more.
    #[test]
    fn a_replica_leaving_waits_for_a_send_on_its_way() {
        let (a, _rx_a) = replica();
        let (b, _rx_b) = replica();
        let replicas = set(&[&a, &b]);
        let sending = replicas.while_member(&a.id).expect("a replica");
        let leaving = {
            let (replicas, id) = (Arc::clone(&replicas), a.id);
            std::thread::spawn(move || replicas.remove(&id))
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!leaving.is_finished(), "it left during a send");
        drop(sending);
        assert!(leaving.join().unwrap());
        assert!(replicas.while_member(&a.id).is_none());
        assert!(replicas.while_member(&b.id).is_some());
    }

    #[tokio::test]
    async fn a_call_goes_to_the_replica_with_the_fewest_in_flight() {
        let (a, mut rx_a) = replica();
        let (b, mut rx_b) = replica();
        let router = ReplicaRouter(set(&[&a, &b]));
        a.remember_executing(Uuid::new_v4());
        a.remember_executing(Uuid::new_v4());
        for _ in 0..2 {
            assert!(matches!(call(&router).await, FunctionResult::Deferred));
        }
        assert!(rx_a.try_recv().is_err(), "a was busier");
        assert!(rx_b.try_recv().is_ok());
        assert!(rx_b.try_recv().is_ok());
        assert_eq!(b.executing_count(), 2);
        // Even now: the turn decides.
        assert!(matches!(call(&router).await, FunctionResult::Deferred));
        assert!(rx_a.try_recv().is_ok() || rx_b.try_recv().is_ok());
    }

    #[tokio::test]
    async fn equally_loaded_replicas_take_turns() {
        let (a, mut rx_a) = replica();
        let (b, mut rx_b) = replica();
        let router = ReplicaRouter(set(&[&a, &b]));
        for _ in 0..4 {
            assert!(matches!(call(&router).await, FunctionResult::Deferred));
            // Answered at once: both stay at 0 in flight.
            a.executing.lock().unwrap().clear();
            b.executing.lock().unwrap().clear();
        }
        let mut to_a = 0;
        while rx_a.try_recv().is_ok() {
            to_a += 1;
        }
        let mut to_b = 0;
        while rx_b.try_recv().is_ok() {
            to_b += 1;
        }
        assert_eq!((to_a, to_b), (2, 2));
    }

    /// A replica drained after a call chose it, before the call counts as in
    /// flight there, does not get it: the drain may have found it idle
    /// already. With every replica drained, one takes it.
    #[tokio::test]
    async fn a_call_leaves_a_replica_drained_since_it_was_chosen() {
        let (a, mut rx_a) = replica();
        let (b, mut rx_b) = replica();
        let router = ReplicaRouter(set(&[&a, &b]));
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        b.remember_executing(Uuid::new_v4());
        // Chosen as `handle_function` returns, sent as its answer is awaited.
        let chosen = router.handle_function(Some(Uuid::new_v4()), "fn".into(), json!({}), None);
        a.drain_until(until);
        assert!(matches!(chosen.await, FunctionResult::Deferred));
        assert!(rx_a.try_recv().is_err(), "the drained replica got the call");
        assert!(rx_b.try_recv().is_ok());
        assert_eq!(a.executing_count(), 0);

        let chosen = router.handle_function(Some(Uuid::new_v4()), "fn".into(), json!({}), None);
        b.drain_until(until);
        assert!(matches!(chosen.await, FunctionResult::Deferred));
        assert!(rx_a.try_recv().is_ok() || rx_b.try_recv().is_ok());
    }

    /// A call that chose its replica before another joined goes to that one
    /// when its own is drained meanwhile.
    #[tokio::test]
    async fn a_call_finds_a_replica_that_joined_since_it_was_made() {
        let (a, mut rx_a) = replica();
        let (b, mut rx_b) = replica();
        let router = ReplicaRouter(set(&[&a]));
        let made = router.handle_function(Some(Uuid::new_v4()), "fn".into(), json!({}), None);
        router.0.add(b.clone());
        a.drain_until(std::time::Instant::now() + std::time::Duration::from_secs(60));
        assert!(matches!(made.await, FunctionResult::Deferred));
        assert!(rx_a.try_recv().is_err(), "the drained replica got the call");
        assert!(rx_b.try_recv().is_ok());
    }

    /// A replica whose queue is full does not hold a call another one has
    /// room for.
    #[tokio::test]
    async fn a_full_queue_does_not_hold_a_call_another_replica_takes() {
        let (tx, _rx_a) = mpsc::channel(1);
        let a = WorkerConnection::new(tx);
        a.channel
            .send(Outbound::Protocol(crate::protocol::Message::Pong))
            .await
            .unwrap();
        let (b, mut rx_b) = replica();
        b.remember_executing(Uuid::new_v4());
        let router = ReplicaRouter(set(&[&a, &b]));
        let sent = tokio::time::timeout(std::time::Duration::from_secs(2), call(&router)).await;
        assert!(sent.is_ok(), "the call waited for the full queue");
        assert!(rx_b.try_recv().is_ok());
        assert_eq!(a.executing_count(), 0);
    }

    /// With every queue full, the call goes to the first replica to have
    /// room, and to that one only. Given up before, it leaves nothing.
    #[tokio::test]
    async fn a_call_takes_the_first_room_among_full_queues() {
        let full = || {
            let (tx, rx) = mpsc::channel(1);
            let replica = WorkerConnection::new(tx);
            replica
                .channel
                .try_send(Outbound::Protocol(crate::protocol::Message::Pong))
                .unwrap();
            (replica, rx)
        };
        let (a, mut rx_a) = full();
        let (b, mut rx_b) = full();
        // `a` is the first choice.
        b.remember_executing(Uuid::new_v4());
        let router = ReplicaRouter(set(&[&a, &b]));
        let wait = std::time::Duration::from_millis(50);
        assert!(tokio::time::timeout(wait, call(&router)).await.is_err());
        assert_eq!((a.executing_count(), b.executing_count()), (0, 1));

        let mut waiting = std::pin::pin!(call(&router));
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        assert!(rx_b.try_recv().is_ok(), "`b` has room from now on");
        let sent = tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await;
        assert!(matches!(sent, Ok(FunctionResult::Deferred)));
        assert!(matches!(
            rx_b.try_recv(),
            Ok(Outbound::Invoke { .. } | Outbound::Protocol(_))
        ));
        assert!(rx_a.try_recv().is_ok(), "what filled the queue of `a`");
        assert!(rx_a.try_recv().is_err(), "the call reached both");
    }

    /// A replica whose channel is closed queued nothing: the call moves on.
    #[tokio::test]
    async fn a_call_not_queued_moves_to_the_next_replica() {
        let (a, rx_a) = replica();
        let (b, mut rx_b) = replica();
        drop(rx_a);
        let router = ReplicaRouter(set(&[&a, &b]));
        for _ in 0..3 {
            assert!(matches!(call(&router).await, FunctionResult::Deferred));
        }
        for _ in 0..3 {
            assert!(rx_b.try_recv().is_ok());
        }
        assert_eq!(a.executing_count(), 0);
    }

    /// Once queued, a call stays with its replica: its closing does not
    /// resend it.
    #[tokio::test]
    async fn a_queued_call_is_never_resent() {
        let (a, mut rx_a) = replica();
        let (b, mut rx_b) = replica();
        let router = ReplicaRouter(set(&[&a]));
        assert!(matches!(call(&router).await, FunctionResult::Deferred));
        assert!(rx_a.try_recv().is_ok());
        router.0.add(b.clone());
        a.cleanup_claimed.store(true, Ordering::SeqCst);
        assert_eq!(
            a.executing_count(),
            1,
            "still a's until it answers or closes"
        );
        assert!(rx_b.try_recv().is_err());
    }

    #[tokio::test]
    async fn with_no_replica_left_a_call_stops() {
        let (a, _rx) = replica();
        a.cleanup_claimed.store(true, Ordering::SeqCst);
        let router = ReplicaRouter(set(&[&a]));
        match call(&router).await {
            FunctionResult::Failure(error) => assert_eq!(error.code, "invocation_stopped"),
            _ => panic!("expected a failure"),
        }
    }
}
