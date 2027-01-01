// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! An observer is in its function's active set before anybody hears that it
//! is `active`: from then on a routed call finds it. These tests stop a change
//! right before the set changes, by holding the lock that serializes it. The
//! others, from [`at_point`] on, change what is registered during an `observe`.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{runtime::Handle, sync::mpsc};
use uuid::Uuid;

use super::{
    Deliver, EngineObserver, FunctionOptions, Observer,
    engine_owned::no_args,
    events::{
        ON_OBSERVERS_CHANGED, register_engine_event_sources,
        test_support::{self, CURRENT_SDK},
    },
    interleave,
};
use crate::{
    engine::{Engine, EngineTrait, Handler, InvocationKind, Outbound, RegisterFunctionRequest},
    function::{FunctionChange, FunctionResult},
    protocol::{DEFAULT_NAMESPACE, Message, ObserverState, observe_codes},
    worker_connections::WorkerConnection,
    workers::worker::{WorkerManagerConfig, rbac_config::RbacConfig, rbac_session::Session},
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

/// Runs `step` at the `n`th point of this thread from now on. In an `observe`
/// the first is in `publish`, the second before it reads again whether the
/// function and the target are registered, the third after that and before
/// its checks, the fourth after them.
fn at_point(n: usize, step: Box<dyn FnOnce()>) {
    interleave::once(move || match n {
        1 => step(),
        _ => at_point(n - 1, step),
    });
}

/// A worker that acks claims and registers the function after the observer
/// joined it: the observer waits for the ack, and is not `active` before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_observer_of_a_function_that_registers_meanwhile_waits_for_the_ack() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, TARGET);
    let (host, mut host_socket) = test_support::worker_with(&engine, CURRENT_SDK);
    let host_id = host.id;
    let (watcher, mut socket) = test_support::worker(&engine);
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (started, registering) = std::sync::mpsc::channel();
    let register = {
        let engine = engine.clone();
        move || {
            let key = (DEFAULT_NAMESPACE.to_string(), SOURCE.to_string());
            engine
                .function_owners
                .insert(key.clone(), (host.id, InvocationKind::Regular));
            let publishing = engine.clone();
            let thread = on_a_thread(move || {
                // Stops where it tells the observers of the function.
                interleave::once(move || released.recv().unwrap());
                let _ = test_support::capture(&publishing, SOURCE);
                let observers = &publishing.observers;
                observers.announce_registration(
                    &publishing,
                    &host,
                    DEFAULT_NAMESPACE,
                    SOURCE,
                    None,
                );
            });
            started.send(thread).unwrap();
            wait_until("registered", || engine.observers.is_registered(&key));
        }
    };
    at_point(2, Box::new(register));
    observe(&engine, &watcher, "o-1").await;
    let early = (told(&mut socket), routed(&engine));
    release.send(()).unwrap();
    registering.recv().unwrap().join().unwrap();
    let late = (told(&mut socket), routed(&engine));
    // Only the reason of `pending` may change.
    let pending = |heard: &[Told]| heard.iter().all(|(_, _, s)| *s == ObserverState::Pending);
    assert!(
        pending(&early.0) && early.1 == 0 && pending(&late.0) && late.1 == 0,
        "before its host hears of it: {early:?}, after: {late:?}"
    );

    let mut revision = None;
    while let Ok(message) = host_socket.try_recv() {
        if let Outbound::Protocol(Message::FunctionRegistered { revision: r, .. }) = message {
            revision = Some(r);
        }
    }
    let (namespace, revision) = (DEFAULT_NAMESPACE, revision.unwrap());
    let observers = &engine.observers;
    observers.observer_ack(host_id, namespace, SOURCE, None, "o-1", revision, None);
    assert_eq!(told(&mut socket), [changed("o-1", ObserverState::Active)]);
    assert_eq!(routed(&engine), 1);
}

/// The function, or the target, registers after `observe` read that it is not
/// registered.
#[tokio::test]
async fn an_observer_whose_function_or_target_registers_after_the_read_goes_active() {
    for (first, last) in [(TARGET, SOURCE), (SOURCE, TARGET)] {
        let engine = Arc::new(Engine::new());
        let _ = test_support::capture(&engine, first);
        let (watcher, mut socket) = test_support::worker(&engine);
        let registering = engine.clone();
        let register = move || drop(test_support::capture(&registering, last));
        at_point(4, Box::new(register));
        observe(&engine, &watcher, "o-1").await;
        let heard = [
            result("o-1", ObserverState::Pending),
            changed("o-1", ObserverState::Active),
        ];
        assert_eq!(told(&mut socket), heard, "{last} registered");
        assert_eq!(routed(&engine), 1, "{last} registered");
    }
}

/// It goes away after `observe` read that it is registered: since before the
/// `observe`, or since a moment in which nothing found the observer.
#[tokio::test]
async fn an_observer_whose_function_or_target_goes_away_after_the_read_is_not_active() {
    for (first, last) in [(TARGET, SOURCE), (SOURCE, TARGET)] {
        for before in [true, false] {
            let engine = Arc::new(Engine::new());
            let _ = test_support::capture(&engine, first);
            let (watcher, mut socket) = test_support::worker(&engine);
            let removing = engine.clone();
            let remove = move || removing.functions.remove(DEFAULT_NAMESPACE, last);
            if before {
                let _ = test_support::capture(&engine, last);
                at_point(4, Box::new(remove));
            } else {
                let registering = engine.clone();
                let hook = async move {
                    let _ = test_support::capture(&registering, last);
                    at_point(4, Box::new(remove));
                };
                *engine.observers.before_publish.lock().unwrap() = Some(Box::pin(hook));
            }
            observe(&engine, &watcher, "o-1").await;
            let what = format!("{last} went away, registered before: {before}");
            let heard = told(&mut socket);
            // A target that was there once suspends it.
            let expected = match before && last == TARGET {
                true => ObserverState::Suspended,
                false => ObserverState::Pending,
            };
            assert_eq!(heard.last().unwrap().2, expected, "{what}");
            assert_eq!(routed(&engine), 0, "{what}");

            let _ = test_support::capture(&engine, last);
            let active = [changed("o-1", ObserverState::Active)];
            assert_eq!(told(&mut socket), active, "{what}");
            assert_eq!(routed(&engine), 1, "{what}");
        }
    }
}

/// The observers of the engine itself: the same.
#[tokio::test]
async fn an_engine_observer_whose_function_or_target_changes_after_the_read_follows_it() {
    for (first, last) in [(TARGET, SOURCE), (SOURCE, TARGET)] {
        for registers in [true, false] {
            let engine = Arc::new(Engine::new());
            let _ = test_support::capture(&engine, first);
            let changing = engine.clone();
            if !registers {
                let _ = test_support::capture(&engine, last);
            }
            let change = move || match registers {
                true => drop(test_support::capture(&changing, last)),
                false => changing.functions.remove(DEFAULT_NAMESPACE, last),
            };
            at_point(4, Box::new(change));
            let key = |id: &str| (DEFAULT_NAMESPACE.to_string(), id.to_string());
            let request = EngineObserver {
                id: "e-1".into(),
                function: key(SOURCE),
                args: no_args(),
                filters: None,
                target: key(TARGET),
                deliver: Deliver::Payload,
                metadata: None,
            };
            engine.observers.observe_as_engine(request).unwrap();
            let observer = engine.observers.get("e-1").unwrap();
            let found = (observer.state() == ObserverState::Active, routed(&engine));
            let expected = (registers, usize::from(registers));
            assert_eq!(found, expected, "{last} registers: {registers}");
        }
    }
}

/// Whoever comes first: the last state is the true one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_state_of_an_observer_says_whether_both_functions_are_registered() {
    let engine = Arc::new(Engine::new());
    let (watcher, mut socket) = test_support::worker(&engine);
    for round in 0..400_u64 {
        let id = format!("o-{round}");
        let names = [format!("{SOURCE}-{round}"), format!("{TARGET}-{round}")];
        let changing = names.clone().map(|name| {
            let engine = engine.clone();
            // It ends registered in two rounds of three.
            let changes = 2 + (round + name.len() as u64) % 3;
            on_a_thread(move || {
                interleave::enable(round + 1);
                for change in 0..changes {
                    match change % 2 {
                        0 => drop(test_support::capture(&engine, &name)),
                        _ => engine.functions.remove(DEFAULT_NAMESPACE, &name),
                    }
                }
            })
        });
        let request = test_support::request(&id, &names[0], &names[1], None);
        let (observing, by) = (engine.clone(), watcher.id);
        interleave::enable(round + 7);
        observing
            .observers
            .observe(&observing, &watcher, request)
            .await;
        for thread in changing {
            thread.join().unwrap();
        }

        let registered = names.each_ref().map(|name| {
            let key = (DEFAULT_NAMESPACE.to_string(), name.clone());
            engine.observers.is_registered(&key)
        });
        let expected = registered == [true, true];
        let observer = engine.observers.get(&id).unwrap();
        let active = observer.state() == ObserverState::Active;
        assert_eq!(active, expected, "round {round}: {registered:?}");
        let last = told(&mut socket).pop().unwrap();
        assert_eq!(last.2, observer.state(), "round {round}");
        engine.observers.unobserve(by, &id);
    }
}

/// The end of an earlier registration, told late during the `observe`, does
/// not hide the function that is there.
#[tokio::test]
async fn a_late_end_of_an_earlier_registration_hides_no_function() {
    for late in [SOURCE, TARGET] {
        let engine = Arc::new(Engine::new());
        for id in [SOURCE, TARGET] {
            let _ = test_support::capture(&engine, id);
        }
        let (watcher, _socket) = test_support::worker(&engine);
        let telling = engine.clone();
        let tell = move || {
            let (ended, observers) = (FunctionChange::Unregistered, &telling.observers);
            observers.on_function_change(ended, DEFAULT_NAMESPACE, late);
        };
        at_point(4, Box::new(tell));
        observe(&engine, &watcher, "o-1").await;
        let observer = engine.observers.get("o-1").unwrap();
        assert_eq!(observer.state(), ObserverState::Active, "{late}");
        assert_eq!(routed(&engine), 1, "{late}");
    }
}

/// Registers `id` as the engine does for a worker: its options first.
fn register(engine: &Engine, id: &str, options: FunctionOptions, format: Value, metadata: Value) {
    engine.observers.set_options(DEFAULT_NAMESPACE, id, options);
    let request = RegisterFunctionRequest {
        function_id: id.to_owned(),
        description: None,
        request_format: Some(format),
        response_format: None,
        metadata: Some(metadata),
    };
    let handler = Handler::new(|_: Value| async { FunctionResult::Success(None) });
    engine.register_function_handler(request, handler);
}

/// A session that may use the functions with `"public": true` alone.
fn session(engine: &Arc<Engine>) -> Session {
    let rules = json!({ "expose_functions": [{ "metadata": { "public": true } }] });
    let rbac: RbacConfig = serde_json::from_value(rules).unwrap();
    Session {
        engine: engine.clone(),
        config: Arc::new(WorkerManagerConfig {
            rbac: Some(rbac),
            ..WorkerManagerConfig::default()
        }),
        ip_address: "127.0.0.1".into(),
        session_id: Uuid::new_v4(),
        namespaces: Default::default(),
        allowed_functions: Vec::new(),
        forbidden_functions: Vec::new(),
        allow_function_registration: true,
        context: Value::Null,
        function_registration_prefix: None,
        fx_seal: None,
        standing: Default::default(),
    }
}

/// The checks of a registration hold also for a function or a target that
/// registers during the `observe`, at each moment of it: before it is
/// published (`0`), then at each point.
#[tokio::test]
async fn a_registration_during_an_observe_is_checked_like_every_other() {
    let args = |args_format| FunctionOptions {
        args_format: Some(args_format),
        ..FunctionOptions::default()
    };
    let unobservable = FunctionOptions {
        observable: false,
        ..FunctionOptions::default()
    };
    let open = FunctionOptions::default;
    let numbers = json!({ "type": "object", "properties": { "n": { "type": "integer" } } });
    let (public, internal) = (json!({ "public": true }), json!({}));
    let forbidden = observe_codes::FORBIDDEN;
    let cases = [
        (
            "observable",
            SOURCE,
            unobservable,
            &public,
            observe_codes::NOT_OBSERVABLE,
        ),
        (
            "args",
            SOURCE,
            args(numbers.clone()),
            &public,
            observe_codes::INVALID_ARGS,
        ),
        (
            "filter path",
            SOURCE,
            open(),
            &public,
            observe_codes::INVALID_FILTER_PATH,
        ),
        (
            "function of the session",
            SOURCE,
            open(),
            &internal,
            forbidden,
        ),
        (
            "target of the session",
            TARGET,
            open(),
            &internal,
            forbidden,
        ),
        (
            "private target",
            TARGET,
            FunctionOptions::private(),
            &public,
            forbidden,
        ),
    ];
    let mut wrong = Vec::new();
    for (check, changes, options, metadata, code) in cases {
        for moment in 0..=4 {
            let engine = Arc::new(Engine::new());
            for id in [SOURCE, TARGET] {
                let options = match check {
                    "args" if id == SOURCE => args(json!({ "type": "object" })),
                    _ => open(),
                };
                register(&engine, id, options, numbers.clone(), public.clone());
            }
            let (mut watcher, mut socket) = test_support::worker(&engine);
            watcher.session = Some(Arc::new(session(&engine)));
            let (registering, options, metadata) =
                (engine.clone(), options.clone(), metadata.clone());
            let format = json!({ "type": "object", "additionalProperties": false });
            let change = move || register(&registering, changes, options, format, metadata);
            match moment {
                0 => {
                    let hook = Box::pin(async move { change() });
                    *engine.observers.before_publish.lock().unwrap() = Some(hook);
                }
                n => at_point(n, Box::new(change)),
            }
            let filters = (check == "filter path").then(|| json!({ "input.n": { "$eq": 1 } }));
            let mut request = test_support::request("o-1", SOURCE, TARGET, filters);
            request.source.args = (check == "args").then(|| json!({ "n": "one" }));
            engine.observers.observe(&engine, &watcher, request).await;

            let observer = engine.observers.get("o-1");
            let reason = observer.as_ref().and_then(|o| o.reason()).map(|e| e.code);
            let state = told(&mut socket).pop().map(|(_, _, state)| state);
            let found = (state, reason.as_deref(), routed(&engine));
            if found != (Some(ObserverState::Error), Some(code), 0) {
                wrong.push(format!("{check}, moment {moment}: {found:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "not refused:\n{}", wrong.join("\n"));
}

/// The function goes away between the read and the checks, and takes its
/// options with it: what they no longer allow is no refusal.
#[tokio::test]
async fn a_function_that_goes_away_during_the_checks_refuses_no_observer() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, TARGET);
    let options = FunctionOptions {
        args_format: Some(json!({ "type": "object" })),
        ..FunctionOptions::default()
    };
    engine
        .observers
        .set_options(DEFAULT_NAMESPACE, SOURCE, options);
    let _ = test_support::capture(&engine, SOURCE);
    let (watcher, mut socket) = test_support::worker(&engine);
    let going = engine.clone();
    let go = move || {
        let key = (DEFAULT_NAMESPACE.to_string(), SOURCE.to_string());
        going.functions.functions.remove(&key);
        let none = FunctionOptions::default();
        going.observers.set_options(DEFAULT_NAMESPACE, SOURCE, none);
    };
    at_point(3, Box::new(go));
    let mut request = test_support::request("o-1", SOURCE, TARGET, None);
    request.source.args = Some(json!({ "n": 1 }));
    engine.observers.observe(&engine, &watcher, request).await;
    // Its event comes last.
    let observers = &engine.observers;
    observers.on_function_change(FunctionChange::Unregistered, DEFAULT_NAMESPACE, SOURCE);
    let heard = told(&mut socket);
    assert_eq!(heard.last().unwrap().2, ObserverState::Pending, "{heard:?}");
}

/// The function is replaced by one that takes observers after the checks of
/// the one before: the refusal is about a function that is gone.
#[tokio::test]
async fn a_function_replaced_after_its_checks_refuses_no_observer() {
    let engine = Arc::new(Engine::new());
    let _ = test_support::capture(&engine, SOURCE);
    let _ = test_support::capture(&engine, TARGET);
    let key = (DEFAULT_NAMESPACE.to_string(), SOURCE.to_string());
    let open = engine.functions.functions.get(&key).unwrap().clone();
    let unobservable = FunctionOptions {
        observable: false,
        ..FunctionOptions::default()
    };
    let (watcher, mut socket) = test_support::worker(&engine);
    let changing = engine.clone();
    let hook = async move {
        let format = json!({ "type": "object" });
        register(&changing, SOURCE, unobservable, format, json!({}));
        let replacing = changing.clone();
        let replace = move || {
            let options = FunctionOptions::default();
            let observers = &replacing.observers;
            observers.set_options(DEFAULT_NAMESPACE, SOURCE, options);
            replacing.functions.functions.insert(key, open);
        };
        at_point(4, Box::new(replace));
    };
    *engine.observers.before_publish.lock().unwrap() = Some(Box::pin(hook));
    observe(&engine, &watcher, "o-1").await;
    // Its event comes last.
    let observers = &engine.observers;
    observers.on_function_change(FunctionChange::Registered, DEFAULT_NAMESPACE, SOURCE);
    let heard = told(&mut socket);
    assert_eq!(heard, [result("o-1", ObserverState::Active)]);
    assert_eq!(routed(&engine), 1);
}

/// The engine hears that its own observer was refused, whenever that is.
#[tokio::test]
async fn an_engine_observer_refused_during_its_creation_is_an_error() {
    let private = FunctionOptions::private();
    let unobservable = FunctionOptions {
        observable: false,
        ..FunctionOptions::default()
    };
    let cases = [
        (SOURCE, unobservable, observe_codes::NOT_OBSERVABLE),
        (TARGET, private, observe_codes::FORBIDDEN),
    ];
    for (changes, options, code) in cases {
        let engine = Arc::new(Engine::new());
        for id in [SOURCE, TARGET] {
            let _ = test_support::capture(&engine, id);
        }
        let changing = engine.clone();
        let format = json!({ "type": "object" });
        let change = move || register(&changing, changes, options, format, json!({}));
        at_point(1, Box::new(change));
        let key = |id: &str| (DEFAULT_NAMESPACE.to_string(), id.to_string());
        let request = EngineObserver {
            id: "e-1".into(),
            function: key(SOURCE),
            args: no_args(),
            filters: None,
            target: key(TARGET),
            deliver: Deliver::Payload,
            metadata: None,
        };
        let refused = engine.observers.observe_as_engine(request);
        assert_eq!(refused.unwrap_err().code, code, "{changes}");
        assert_eq!(routed(&engine), 0, "{changes}");
    }
}
