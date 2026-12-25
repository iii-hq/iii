// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! An observer is in its function's active set before anybody hears that it
//! is `active`: from then on a routed call finds it. Each test stops a change
//! right before the set changes, by holding the lock that serializes it.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::json;
use tokio::{runtime::Handle, sync::mpsc};
use uuid::Uuid;

use super::{
    Observer,
    events::{
        ON_OBSERVERS_CHANGED, register_engine_event_sources,
        test_support::{self, CURRENT_SDK},
    },
    interleave,
};
use crate::{
    engine::{Engine, InvocationKind, Outbound},
    protocol::{DEFAULT_NAMESPACE, Message, ObserverState},
    worker_connections::WorkerConnection,
};

const SOURCE: &str = "test::src";
const TARGET: &str = "test::dst";

type Socket = mpsc::Receiver<Outbound>;
type Told = (&'static str, String, ObserverState);

/// What a worker was told of its observers since the last time.
fn told(socket: &mut Socket) -> Vec<Told> {
    let mut told = Vec::new();
    while let Ok(message) = socket.try_recv() {
        match message {
            Outbound::Protocol(Message::ObserveResult { id, state, .. }) => {
                told.push(("result", id, state));
            }
            Outbound::Protocol(Message::ObserverStateChanged { id, state, .. }) => {
                told.push(("changed", id, state));
            }
            _ => {}
        }
    }
    told
}

fn result(id: &str, state: ObserverState) -> Told {
    ("result", id.to_owned(), state)
}

fn changed(id: &str, state: ObserverState) -> Told {
    ("changed", id.to_owned(), state)
}

/// How many observers a routed call of [`SOURCE`] finds.
fn routed(engine: &Engine) -> usize {
    engine
        .observers
        .watch(DEFAULT_NAMESPACE, SOURCE)
        .map_or(0, |set| set.observers.len())
}

async fn observe(engine: &Arc<Engine>, watcher: &WorkerConnection, id: &str) {
    let request = test_support::request(id, SOURCE, TARGET, None);
    engine.observers.observe(engine, watcher, request).await;
}

/// A thread for one change, in this test's runtime.
fn on_a_thread(change: impl FnOnce() + Send + 'static) -> std::thread::JoinHandle<()> {
    let handle = Handle::current();
    std::thread::spawn(move || {
        let _entered = handle.enter();
        change();
    })
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "never: {what}");
        std::thread::yield_now();
    }
}

/// Runs `change`, which makes `ids` active, up to where it changes the active
/// set; then `meanwhile`; then the rest of `change`.
fn stopped_before_the_set(
    engine: &Arc<Engine>,
    ids: &[&str],
    change: impl FnOnce() + Send + 'static,
    meanwhile: impl FnOnce(),
) {
    let held = engine.observers.rebuild.write();
    let changing = on_a_thread(change);
    for id in ids {
        let active = || engine.observers.get(id).is_some_and(|o| o.is_active());
        wait_until("active", active);
        // Takes the status lock: the change under it is complete.
        let _ = engine.observers.get(id).unwrap().state();
    }
    assert_eq!(routed(engine), 0);
    meanwhile();
    drop(held);
    changing.join().unwrap();
}

/// Runs `change`, which makes `o-1` active, and `end` between that and the
/// change of the active set. `o-1` is in no set after both.
fn ends_before_it_joins(
    engine: &Arc<Engine>,
    change: impl FnOnce() + Send + 'static,
    end: impl FnOnce(&Arc<Engine>) + Send + 'static,
) -> Arc<Observer> {
    let mut ending = None;
    stopped_before_the_set(engine, &["o-1"], change, || {
        let observer = engine.observers.get("o-1").unwrap();
        let engine = engine.clone();
        let thread = on_a_thread(move || end(&engine));
        wait_until("no longer active", || !observer.is_active());
        ending = Some((thread, observer));
    });
    let (thread, observer) = ending.unwrap();
    thread.join().unwrap();
    assert_eq!(routed(engine), 0);
    assert!(!observer.in_active_set());
    observer
}

/// A worker that hosts [`SOURCE`] and acks its observers.
fn host(engine: &Arc<Engine>) -> (WorkerConnection, Socket) {
    let _ = test_support::capture(engine, SOURCE);
    let (host, socket) = test_support::worker_with(engine, CURRENT_SDK);
    engine.function_owners.insert(
        (DEFAULT_NAMESPACE.to_string(), SOURCE.to_string()),
        (host.id, InvocationKind::Regular),
    );
    let observers = &engine.observers;
    observers.announce_registration(engine, &host, DEFAULT_NAMESPACE, SOURCE, None);
    (host, socket)
}

/// The host's ack of `o-1`, as it was announced last.
fn ack(engine: &Arc<Engine>, host: Uuid, socket: &mut Socket) -> impl FnOnce() + Send + 'static {
    let mut announced = None;
    while let Ok(message) = socket.try_recv() {
        if let Outbound::Protocol(Message::ObserverAdded { revision, .. }) = message {
            announced = Some(revision);
        }
    }
    let revision = announced.expect("the host heard of the observer");
    let engine = engine.clone();
    move || {
        let namespace = DEFAULT_NAMESPACE;
        engine
            .observers
            .observer_ack(host, namespace, SOURCE, None, "o-1", revision, None);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_acked_observer_joins_before_its_worker_hears_active() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, TARGET);
    let (host, mut host_socket) = host(&engine);
    let (watcher, mut socket) = test_support::worker(&engine);
    observe(&engine, &watcher, "o-1").await;
    assert_eq!(told(&mut socket), [result("o-1", ObserverState::Pending)]);

    let ack = ack(&engine, host.id, &mut host_socket);
    let observer = engine.observers.get("o-1").unwrap();
    stopped_before_the_set(&engine, &["o-1"], ack, || {
        assert_eq!(told(&mut socket), [], "it is in no set yet");
        assert_eq!(observer.state(), ObserverState::Pending);
    });
    assert_eq!(told(&mut socket), [changed("o-1", ObserverState::Active)]);
    assert_eq!(observer.state(), ObserverState::Active);
    assert_eq!(routed(&engine), 1);
}

/// No worker that acks hosts the function: the answer itself says `active`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observer_active_at_creation_joins_before_its_worker_hears_it() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, SOURCE);
    let _ = test_support::capture(&engine, TARGET);
    let (watcher, mut socket) = test_support::worker(&engine);
    let observing = {
        let engine = engine.clone();
        move || Handle::current().block_on(observe(&engine, &watcher, "o-1"))
    };
    stopped_before_the_set(&engine, &["o-1"], observing, || {
        assert_eq!(told(&mut socket), [], "it is in no set yet");
    });
    assert_eq!(told(&mut socket), [result("o-1", ObserverState::Active)]);
    assert_eq!(routed(&engine), 1);
}

/// The observed function registers after its observers: they join together.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observers_of_a_function_that_registers_join_before_their_worker_hears_active() {
    join_on_registration(TARGET, SOURCE).await;
}

/// So do the observers that wait for their target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observers_of_a_target_that_registers_join_before_their_worker_hears_active() {
    join_on_registration(SOURCE, TARGET).await;
}

async fn join_on_registration(first: &'static str, last: &'static str) {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, first);
    let (watcher, mut socket) = test_support::worker(&engine);
    let ids = ["o-1", "o-2", "o-3"];
    for id in ids {
        observe(&engine, &watcher, id).await;
    }
    let pending = ids.map(|id| result(id, ObserverState::Pending));
    assert_eq!(told(&mut socket), pending);
    // The second time it registers again.
    for _ in 0..2 {
        let registering = {
            let engine = engine.clone();
            move || drop(test_support::capture(&engine, last))
        };
        stopped_before_the_set(&engine, &ids, registering, || {
            assert_eq!(told(&mut socket), [], "they are in no set yet");
        });
        let mut heard = told(&mut socket);
        heard.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(heard, ids.map(|id| changed(id, ObserverState::Active)));
        assert_eq!(routed(&engine), ids.len());

        engine.functions.remove(DEFAULT_NAMESPACE, last);
        assert_eq!(told(&mut socket).len(), ids.len());
        assert_eq!(routed(&engine), 0);
    }
}

/// Its worker drops the observer after it became active and before it joined.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observer_that_ends_before_it_joins_stays_in_no_set() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, TARGET);
    let (host, mut host_socket) = host(&engine);
    let (watcher, mut socket) = test_support::worker(&engine);
    observe(&engine, &watcher, "o-1").await;
    told(&mut socket);

    let ack = ack(&engine, host.id, &mut host_socket);
    let observer = ends_before_it_joins(&engine, ack, move |engine| {
        engine.observers.unobserve(watcher.id, "o-1");
    });
    let heard = [
        changed("o-1", ObserverState::Active),
        changed("o-1", ObserverState::Disposed),
    ];
    assert_eq!(told(&mut socket), heard);
    assert_eq!(observer.state(), ObserverState::Disposed);
    assert!(engine.observers.get("o-1").is_none());
}

/// So for one that is active from its creation: its answer goes out first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observer_that_ends_during_its_creation_stays_in_no_set() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, SOURCE);
    let _ = test_support::capture(&engine, TARGET);
    let (watcher, mut socket) = test_support::worker(&engine);
    let connection = watcher.id;
    let observing = {
        let engine = engine.clone();
        move || Handle::current().block_on(observe(&engine, &watcher, "o-1"))
    };
    ends_before_it_joins(&engine, observing, move |engine| {
        engine.observers.unobserve(connection, "o-1");
    });
    let heard = [
        result("o-1", ObserverState::Active),
        changed("o-1", ObserverState::Disposed),
    ];
    assert_eq!(told(&mut socket), heard);
    assert!(engine.observers.get("o-1").is_none());
}

/// Its worker disconnects in that moment: that connection hears nothing more.
/// The one that reattaches hears `active`, with the observer in the set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observer_whose_worker_leaves_before_it_joins_stays_in_no_set() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, TARGET);
    let (host, mut host_socket) = host(&engine);
    let (watcher, mut socket) = test_support::worker(&engine);
    observe(&engine, &watcher, "o-1").await;
    told(&mut socket);

    let first = ack(&engine, host.id, &mut host_socket);
    let (left, token) = (watcher.id, watcher.reattach_token);
    let observer = ends_before_it_joins(&engine, first, move |engine| {
        engine.observers.connection_closed(left, token);
    });
    assert_eq!(told(&mut socket), []);
    assert_eq!(observer.state(), ObserverState::Suspended);

    let (back, mut back_socket) = test_support::worker(&engine);
    let token = token.to_string();
    let observers = &engine.observers;
    assert!(observers.reattach(&engine, left, Some(&token), &back).await);
    assert_eq!(routed(&engine), 0, "its host did not ack it again yet");
    told(&mut back_socket);

    let again = ack(&engine, host.id, &mut host_socket);
    stopped_before_the_set(&engine, &["o-1"], again, || {
        assert_eq!(told(&mut back_socket), [], "it is in no set yet");
    });
    let active = [changed("o-1", ObserverState::Active)];
    assert_eq!(told(&mut back_socket), active);
    assert_eq!(told(&mut socket), []);
    assert_eq!(routed(&engine), 1);
}

/// A replayed `observe` in that moment is not answered `active` either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_is_not_answered_active_before_the_observer_joins() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, TARGET);
    let (host, mut host_socket) = host(&engine);
    let (watcher, mut socket) = test_support::worker(&engine);
    observe(&engine, &watcher, "o-1").await;
    told(&mut socket);

    let ack = ack(&engine, host.id, &mut host_socket);
    let observer = engine.observers.get("o-1").unwrap();
    stopped_before_the_set(&engine, &["o-1"], ack, || {
        let answered = engine.observers.answer_replay(&observer, watcher.id);
        assert!(answered.is_ok());
    });
    let heard = [
        result("o-1", ObserverState::Pending),
        changed("o-1", ObserverState::Active),
    ];
    assert_eq!(told(&mut socket), heard);
}

/// One during the creation: each `observe` gets its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_during_the_creation_is_answered_after_it() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, SOURCE);
    let _ = test_support::capture(&engine, TARGET);
    let (watcher, mut socket) = test_support::worker(&engine);
    let connection = watcher.id;
    let observing = {
        let engine = engine.clone();
        move || Handle::current().block_on(observe(&engine, &watcher, "o-1"))
    };
    stopped_before_the_set(&engine, &["o-1"], observing, || {
        let observer = engine.observers.get("o-1").unwrap();
        let answered = engine.observers.answer_replay(&observer, connection);
        assert!(answered.is_ok());
    });
    let heard = [
        result("o-1", ObserverState::Pending),
        result("o-1", ObserverState::Pending),
        changed("o-1", ObserverState::Active),
    ];
    assert_eq!(told(&mut socket), heard);
}

/// A worker that acks takes the function during the creation: its `observe`
/// is answered `pending`, and it hears `active` after the ack alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observer_whose_function_a_worker_takes_during_the_creation_is_answered_pending() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, SOURCE);
    let _ = test_support::capture(&engine, TARGET);
    let (watcher, mut socket) = test_support::worker(&engine);
    let hosting = Arc::new(std::sync::Mutex::new(None));
    let take = {
        let (engine, hosting) = (engine.clone(), hosting.clone());
        move || {
            let (host, host_socket) = test_support::worker_with(&engine, CURRENT_SDK);
            engine.function_owners.insert(
                (DEFAULT_NAMESPACE.to_string(), SOURCE.to_string()),
                (host.id, InvocationKind::Regular),
            );
            *hosting.lock().unwrap() = Some((host, host_socket));
        }
    };
    interleave::once(take);
    observe(&engine, &watcher, "o-1").await;
    assert_eq!(told(&mut socket), [result("o-1", ObserverState::Pending)]);
    assert_eq!(routed(&engine), 0);

    // It was not `active` for anybody: no target does not suspend it.
    engine.functions.remove(DEFAULT_NAMESPACE, TARGET);
    let _ = test_support::capture(&engine, TARGET);
    let heard = told(&mut socket);
    let pending = heard.iter().all(|(_, _, s)| *s == ObserverState::Pending);
    assert!(pending, "{heard:?}");

    let (host, mut host_socket) = hosting.lock().unwrap().take().unwrap();
    let _ = test_support::capture(&engine, SOURCE);
    let observers = &engine.observers;
    observers.announce_registration(&engine, &host, DEFAULT_NAMESPACE, SOURCE, None);
    let mut revision = None;
    while let Ok(message) = host_socket.try_recv() {
        if let Outbound::Protocol(Message::FunctionRegistered { revision: r, .. }) = message {
            revision = Some(r);
        }
    }
    let (namespace, revision) = (DEFAULT_NAMESPACE, revision.unwrap());
    observers.observer_ack(host.id, namespace, SOURCE, None, "o-1", revision, None);
    assert_eq!(told(&mut socket), [changed("o-1", ObserverState::Active)]);
    assert_eq!(routed(&engine), 1);
}

/// An observer of `engine::on-observers-changed` with one fire and no filter:
/// its own `active` does not take that fire, at its creation or later.
#[tokio::test]
async fn an_observer_of_the_observers_does_not_get_its_own_active() {
    for target_first in [true, false] {
        let engine = Arc::new(Engine::new());
        register_engine_event_sources(&engine);
        let _ = test_support::capture(&engine, SOURCE);
        let (watcher, _socket) = test_support::worker(&engine);
        let mut request = test_support::request("changes", ON_OBSERVERS_CHANGED, TARGET, None);
        request.source.raw_input = true;
        request.max_fires = Some(1);
        let mut events = target_first.then(|| test_support::capture(&engine, TARGET));
        engine.observers.observe(&engine, &watcher, request).await;
        let events = events.get_or_insert_with(|| test_support::capture(&engine, TARGET));
        let changes = engine.observers.get("changes").unwrap();
        assert_eq!(changes.state(), ObserverState::Active);

        let other = test_support::request("other", SOURCE, "test::nobody", None);
        engine.observers.observe(&engine, &watcher, other).await;
        let event = test_support::next(events).await;
        assert_eq!(event["observer_id"], "other", "{event}");
        assert_eq!(changes.state(), ObserverState::Disposed, "its one fire");
    }
}

/// The other observers of these events hear that `active` as every other: once
/// it joined.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_active_of_an_observer_of_the_observers_is_told_after_it_joins() {
    let engine = Arc::new(Engine::new());
    register_engine_event_sources(&engine);
    let mut events = test_support::capture(&engine, TARGET);
    let _ = test_support::capture(&engine, "test::nobody");
    let (watcher, _socket) = test_support::worker(&engine);
    let request = |id, target| {
        let mut request = test_support::request(id, ON_OBSERVERS_CHANGED, target, None);
        request.source.raw_input = true;
        request
    };
    let first = request("first", TARGET);
    engine.observers.observe(&engine, &watcher, first).await;
    let observing = {
        let (engine, last) = (engine.clone(), request("last", "test::nobody"));
        move || Handle::current().block_on(engine.observers.observe(&engine, &watcher, last))
    };
    stopped_before_the_set(&engine, &["last"], observing, || {
        std::thread::sleep(Duration::from_millis(100));
        let early = events.try_recv();
        assert!(early.is_err(), "it is in no set yet: {early:?}");
    });
    let event = test_support::next(&mut events).await;
    let told = (&event["observer_id"], &event["state"]);
    assert_eq!(told, (&json!("last"), &json!("active")));
}
