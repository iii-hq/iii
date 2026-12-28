// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

mod args;
mod middleware;

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

use crate::{
    engine::{Engine, EngineTrait, Handler, Outbound, RegisterFunctionRequest},
    function::FunctionResult,
    fx::{Grade, WorkerFx},
    observer::events::{ON_WORKERS_CHANGED, register_engine_event_sources, test_support},
    protocol::{DEFAULT_NAMESPACE, Message, ObserverState},
    worker_connections::WorkerConnection,
};

const SOURCE: &str = "test::source";
const TARGET: &str = "test::target";
const OBSERVER: &str = "fx-observer";
const WAIT: Duration = Duration::from_secs(5);

fn tier(engine: &Engine, creator: &WorkerConnection, read: Value) {
    tier_effects(engine, creator, json!({"read": read, "connects": "all"}));
}

fn tier_effects(engine: &Engine, creator: &WorkerConnection, effects: Value) {
    let fx = WorkerFx::parse(&json!({"tiers": [{
        "name": "reader", "grade": "declared", "effects": effects
    }]}))
    .unwrap();
    let scope = fx.scope(Some("viewer"), &creator.id.to_string()).unwrap();
    engine.set_worker_fx(&creator.id, fx, scope);
}

fn worker(
    engine: &Engine,
    name: &str,
    features: &[&str],
) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let (worker, rx) = test_support::worker_with(engine, features);
    engine
        .worker_registry
        .workers
        .get_mut(&worker.id)
        .unwrap()
        .name = Some(name.into());
    (worker, rx)
}

async fn send(engine: &Engine, worker: &WorkerConnection, frame: Value) {
    engine
        .router_msg(worker, &serde_json::from_value(frame).unwrap())
        .await
        .unwrap();
}

async fn next(rx: &mut mpsc::Receiver<Outbound>) -> Message {
    tokio::time::timeout(WAIT, rx.recv())
        .await
        .unwrap()
        .unwrap()
        .into_message()
        .unwrap()
}

fn registration(key: &str, list: Value, bound_schema: Option<Value>) -> Message {
    let mut frame =
        json!({"type":"registerfunction", "id":key, "effects":{"grade":"confirmed", "list":list}});
    if let Some(schema) = bound_schema {
        frame["bound"] = json!("read-only");
        frame["request_format"] = schema;
    }
    serde_json::from_value(frame).unwrap()
}

async fn register(engine: &Engine, worker: &WorkerConnection, key: &str, effects: Value) {
    engine
        .router_msg(worker, &registration(key, effects, None))
        .await
        .unwrap();
}

async fn observe(
    engine: &Arc<Engine>,
    creator: &WorkerConnection,
    rx: &mut mpsc::Receiver<Outbound>,
    source: &str,
    state: ObserverState,
) -> Option<crate::protocol::ErrorBody> {
    let mut req = test_support::request(OBSERVER, source, TARGET, None);
    req.source.raw_input = true;
    req.max_in_flight = Some(1);
    engine.observers.observe(engine, creator, req).await;
    observe_result(rx, state).await
}

async fn observe_result(
    rx: &mut mpsc::Receiver<Outbound>,
    state: ObserverState,
) -> Option<crate::protocol::ErrorBody> {
    let Message::ObserveResult {
        id,
        state: observed,
        error,
        ..
    } = next(rx).await
    else {
        panic!("expected an observer creation result");
    };
    assert_eq!(id, OBSERVER);
    assert_eq!(observed, state);
    error
}

fn assert_state(engine: &Engine, state: ObserverState) {
    assert_eq!(engine.observers.get(OBSERVER).unwrap().state(), state);
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("observer did not reach the expected condition");
}

fn denied(engine: &Engine) -> bool {
    engine
        .observers
        .get(OBSERVER)
        .unwrap()
        .failure_snapshot()
        .get("FX_DENIED")
        == Some(&1)
}

fn emit(engine: &Engine, source: &str) {
    engine.observers.emit(DEFAULT_NAMESPACE, source, || {
        Some(json!({"event":"worker_connected", "worker_id":"test"}))
    });
}

#[tokio::test]
async fn missing_source_is_pending_then_an_allowed_engine_source_delivers() {
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    tier(&engine, &creator, json!([]));
    let mut sink = test_support::capture(&engine, TARGET);
    observe(
        &engine,
        &creator,
        &mut replies,
        ON_WORKERS_CHANGED,
        ObserverState::Pending,
    )
    .await;
    assert_state(&engine, ObserverState::Pending);

    register_engine_event_sources(&engine);
    assert_state(&engine, ObserverState::Active);
    emit(&engine, ON_WORKERS_CHANGED);
    assert_eq!(test_support::next(&mut sink).await["worker_id"], "test");
}

#[tokio::test]
async fn missing_target_is_pending_then_an_allowed_target_delivers() {
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    tier(&engine, &creator, json!([]));
    register_engine_event_sources(&engine);
    observe(
        &engine,
        &creator,
        &mut replies,
        ON_WORKERS_CHANGED,
        ObserverState::Pending,
    )
    .await;
    assert_state(&engine, ObserverState::Pending);

    let mut sink = test_support::capture(&engine, TARGET);
    assert_state(&engine, ObserverState::Active);
    emit(&engine, ON_WORKERS_CHANGED);
    assert_eq!(test_support::next(&mut sink).await["worker_id"], "test");
}

#[tokio::test]
async fn a_later_denied_target_stays_pending_until_the_creator_can_call_it() {
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    let (target, mut sink) = worker(&engine, "sink", test_support::FX_DELIVERY);
    tier(&engine, &creator, json!([]));
    register_engine_event_sources(&engine);
    observe(
        &engine,
        &creator,
        &mut replies,
        ON_WORKERS_CHANGED,
        ObserverState::Pending,
    )
    .await;

    let publication = test_support::publish_fx(
        &engine,
        &target,
        &mut sink,
        registration(
            TARGET,
            json!([{"kind":"write", "name":"sink:events"}]),
            None,
        ),
    )
    .await;
    assert_fx_pending(&engine);
    assert!(
        matches!(next(&mut replies).await, Message::ObserverStateChanged {
        state: ObserverState::Pending, reason: Some(reason), ..
    } if reason.code == "FX_DENIED")
    );
    emit(&engine, ON_WORKERS_CHANGED);
    assert_eq!(engine.observers.in_flight(OBSERVER), Some((0, 0)));
    assert!(sink.try_recv().is_err());

    tier_effects(
        &engine,
        &creator,
        json!({"read": [], "write": ["sink"], "connects": "all"}),
    );
    assert_state(&engine, ObserverState::Active);
    emit(&engine, ON_WORKERS_CHANGED);
    assert!(
        matches!(next(&mut sink).await, Message::InvokeFunction { function_id, fx_context: Some(_), publication_id, .. }
        if function_id == TARGET && publication_id == Some(publication))
    );
}

fn assert_fx_pending(engine: &Engine) {
    let (state, reason) = engine.observers.get(OBSERVER).unwrap().snapshot_state();
    assert_eq!(state, ObserverState::Pending);
    assert_eq!(reason.unwrap().code, "FX_DENIED");
    assert!(
        engine
            .observers
            .watch(DEFAULT_NAMESPACE, ON_WORKERS_CHANGED)
            .is_none()
    );
}

async fn observe_missing_target(
    engine: &Arc<Engine>,
    target_namespace: Option<&str>,
) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let (creator, mut replies) = worker(engine, "viewer", test_support::CAPTURE_ONLY);
    tier(engine, &creator, json!([]));
    register_engine_event_sources(engine);
    let mut req = test_support::request(OBSERVER, ON_WORKERS_CHANGED, TARGET, None);
    req.target.namespace = target_namespace.map(str::to_owned);
    engine.observers.observe(engine, &creator, req).await;
    assert!(
        observe_result(&mut replies, ObserverState::Pending)
            .await
            .is_none()
    );
    (creator, replies)
}

async fn next_fx_denial(rx: &mut mpsc::Receiver<Outbound>) -> crate::protocol::ErrorBody {
    let Message::ObserverStateChanged {
        id,
        state: ObserverState::Pending,
        reason: Some(reason),
        ..
    } = next(rx).await
    else {
        panic!("expected a pending observer's FX denial");
    };
    assert_eq!(id, OBSERVER);
    assert_eq!(reason.code, "FX_DENIED");
    reason
}

#[tokio::test]
async fn a_late_transitive_target_dependency_activates_a_pending_observer() {
    const TARGET_NAMESPACE: &str = "target-namespace";
    let engine = Arc::new(Engine::new());
    let (_creator, mut replies) = observe_missing_target(&engine, Some(TARGET_NAMESPACE)).await;
    let (target, mut sink) = worker(&engine, "sink", test_support::FX_DELIVERY);
    let (dependency, _socket) = worker(&engine, "dependency", &[]);
    for host in [&target, &dependency] {
        engine.begin_namespace_resolution(host);
        engine
            .resolve_connection_namespace(host, TARGET_NAMESPACE)
            .await;
    }
    const MIDDLE: &str = "dependency::middle";
    const LEAF: &str = "dependency::leaf";
    register(
        &engine,
        &dependency,
        MIDDLE,
        json!([{"kind":"call", "function":LEAF}]),
    )
    .await;
    let publication = test_support::publish_fx(
        &engine,
        &target,
        &mut sink,
        registration(TARGET, json!([{"kind":"call", "function":MIDDLE}]), None),
    )
    .await;
    assert_fx_pending(&engine);
    next_fx_denial(&mut replies).await;

    // A worker publication with the same ID in the creator's namespace is not
    // the dependency. (A function the engine hosts in `default` would be: see
    // `an_engine_function_in_default_activates_a_pending_observer_of_another_namespace`.)
    let (other, _other_socket) = worker(&engine, "other", &[]);
    register(&engine, &other, LEAF, json!([])).await;
    assert_fx_pending(&engine);
    assert!(matches!(
        replies.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    register(&engine, &dependency, LEAF, json!([])).await;

    assert_state(&engine, ObserverState::Active);
    assert!(matches!(
        next(&mut replies).await,
        Message::ObserverStateChanged {
            state: ObserverState::Active,
            reason: None,
            ..
        }
    ));
    emit(&engine, ON_WORKERS_CHANGED);
    assert!(
        matches!(next(&mut sink).await, Message::InvokeFunction { function_id, fx_context: Some(_), publication_id, .. }
        if function_id == TARGET && publication_id == Some(publication))
    );
}

/// The SDKs route `engine::*` and `configuration::*` to `default`. A target in
/// another namespace that calls a function the engine hosts there stays pending
/// while the engine does not host it; a change in `default` refreshes the
/// target's namespace, and the observer becomes active.
#[tokio::test]
async fn an_engine_function_in_default_activates_a_pending_observer_of_another_namespace() {
    const TARGET_NAMESPACE: &str = "target-namespace";
    const HOSTED: &str = "configuration::get";
    let engine = Arc::new(Engine::new());
    let (_creator, mut replies) = observe_missing_target(&engine, Some(TARGET_NAMESPACE)).await;
    let (target, mut sink) = worker(&engine, "sink", test_support::FX_DELIVERY);
    engine.begin_namespace_resolution(&target);
    engine
        .resolve_connection_namespace(&target, TARGET_NAMESPACE)
        .await;
    let publication = test_support::publish_fx(
        &engine,
        &target,
        &mut sink,
        registration(TARGET, json!([{"kind":"call", "function":HOSTED}]), None),
    )
    .await;
    assert_fx_pending(&engine);
    next_fx_denial(&mut replies).await;

    let _hosted = test_support::capture(&engine, HOSTED);

    assert_state(&engine, ObserverState::Active);
    assert!(matches!(
        next(&mut replies).await,
        Message::ObserverStateChanged {
            state: ObserverState::Active,
            reason: None,
            ..
        }
    ));
    emit(&engine, ON_WORKERS_CHANGED);
    assert!(
        matches!(next(&mut sink).await, Message::InvokeFunction { function_id, fx_context: Some(_), publication_id, .. }
        if function_id == TARGET && publication_id == Some(publication))
    );
}

#[tokio::test]
async fn a_target_bound_refreshes_when_a_dependency_arrives_without_any_creator_scope() {
    const LEAF: &str = "dependency::leaf";
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    let (target, mut sink) = worker(&engine, "sink", test_support::FX_DELIVERY);
    let (dependency, _socket) = worker(&engine, "dependency", &[]);
    register_engine_event_sources(&engine);
    observe(
        &engine,
        &creator,
        &mut replies,
        ON_WORKERS_CHANGED,
        ObserverState::Pending,
    )
    .await;

    let publication = test_support::publish_fx(
        &engine,
        &target,
        &mut sink,
        registration(
            TARGET,
            json!([{"kind":"call", "function":LEAF}]),
            Some(Value::Null),
        ),
    )
    .await;
    assert!(!engine.worker_registry.has_fx_scope());
    assert_fx_pending(&engine);
    next_fx_denial(&mut replies).await;

    register(&engine, &dependency, LEAF, json!([])).await;
    assert_state(&engine, ObserverState::Active);
    emit(&engine, ON_WORKERS_CHANGED);
    assert!(matches!(next(&mut sink).await, Message::InvokeFunction {
        function_id, fx_context: Some(_), publication_id, ..
    } if function_id == TARGET && publication_id == Some(publication)));
}

#[tokio::test]
async fn raising_only_the_target_workers_ceiling_rechecks_other_workers_observers() {
    let engine = Arc::new(Engine::new());
    let (_creator, mut replies) = observe_missing_target(&engine, None).await;
    let (target, mut sink) = worker(&engine, "sink", test_support::FX_DELIVERY);
    let set_ceiling = |ceiling| {
        engine.set_worker_fx(
            &target.id,
            WorkerFx {
                ceiling: Some(ceiling),
                ..Default::default()
            },
            None,
        );
    };
    set_ceiling(Grade::Unknown);
    let publication = test_support::publish_fx(
        &engine,
        &target,
        &mut sink,
        registration(TARGET, json!([]), None),
    )
    .await;
    assert_fx_pending(&engine);
    next_fx_denial(&mut replies).await;

    set_ceiling(Grade::Confirmed);
    assert_state(&engine, ObserverState::Active);
    assert!(matches!(
        next(&mut replies).await,
        Message::ObserverStateChanged {
            state: ObserverState::Active,
            reason: None,
            ..
        }
    ));
    emit(&engine, ON_WORKERS_CHANGED);
    assert!(
        matches!(next(&mut sink).await, Message::InvokeFunction { function_id, fx_context: Some(_), publication_id, .. }
        if function_id == TARGET && publication_id == Some(publication))
    );

    // Recovery does not exempt later deliveries from the current policy.
    set_ceiling(Grade::Unknown);
    emit(&engine, ON_WORKERS_CHANGED);
    wait_until(|| denied(&engine)).await;
    assert!(matches!(
        sink.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn refreshing_an_equal_fx_denial_does_not_send_another_notification() {
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = observe_missing_target(&engine, None).await;
    let (target, _sink) = worker(&engine, "sink", &[]);
    register(
        &engine,
        &target,
        TARGET,
        json!([{"kind":"write", "name":"sink:events"}]),
    )
    .await;
    next_fx_denial(&mut replies).await;

    engine
        .observers
        .refresh_pending_fx_in_namespace(DEFAULT_NAMESPACE);
    engine.observers.refresh_pending_fx(creator.id);

    assert_fx_pending(&engine);
    assert!(matches!(
        replies.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn changed_fx_denial_details_are_reported_while_the_observer_stays_pending() {
    let engine = Arc::new(Engine::new());
    let (_creator, mut replies) = observe_missing_target(&engine, None).await;
    let (target, _sink) = worker(&engine, "sink", &[]);
    register(
        &engine,
        &target,
        TARGET,
        json!([{"kind":"write", "name":"sink:events"}]),
    )
    .await;
    let before = next_fx_denial(&mut replies).await;

    // The new publication changes the diagnostic's graph version, but
    // does not change the effect that made this target inadmissible.
    register(&engine, &target, "sink::unrelated", json!([])).await;
    let after = next_fx_denial(&mut replies).await;

    assert_eq!(before.message, after.message);
    assert_ne!(
        before.details.as_ref().unwrap()["graph_version"],
        after.details.as_ref().unwrap()["graph_version"]
    );
    assert_fx_pending(&engine);
    let (_, current) = engine.observers.get(OBSERVER).unwrap().snapshot_state();
    assert_eq!(current.unwrap().details, after.details);
    assert!(matches!(
        replies.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn a_denied_source_is_rechecked_on_source_and_target_reregistration() {
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    let (host, _socket) = worker(&engine, "alpha", &[]);
    let _target = test_support::capture(&engine, TARGET);
    tier(&engine, &creator, json!([]));
    observe(
        &engine,
        &creator,
        &mut replies,
        SOURCE,
        ObserverState::Pending,
    )
    .await;
    register(&engine, &host, SOURCE, json!([])).await;
    assert_fx_pending(&engine);
    assert!(engine.observers.watch(DEFAULT_NAMESPACE, SOURCE).is_none());

    let (target, _socket) = worker(&engine, "sink", &[]);
    register(&engine, &target, TARGET, json!([])).await;
    assert_fx_pending(&engine);
    send(
        &engine,
        &host,
        json!({"type":"unregisterfunction", "id":SOURCE}),
    )
    .await;
    let _now_hosted = test_support::capture(&engine, SOURCE);
    assert_state(&engine, ObserverState::Active);
}

#[tokio::test]
async fn creation_waits_for_the_exact_visible_target_to_finish_publication() {
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    tier(&engine, &creator, json!([]));
    register_engine_event_sources(&engine);
    let listener = engine.functions.observer_listener_for_test();
    let entered = Arc::new(Notify::new());
    let (release, wait) = std::sync::mpsc::channel();
    engine.functions.set_observer_listener(Arc::new({
        let entered = entered.clone();
        let wait = std::sync::Mutex::new(wait);
        move |change, ns, id, handler| {
            if id == TARGET {
                entered.notify_one();
                wait.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
            listener(change, ns, id, handler);
        }
    }));
    let publishing = tokio::task::spawn_blocking({
        let engine = engine.clone();
        move || test_support::capture(&engine, TARGET)
    });
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .unwrap();
    let (blocked, _socket) = worker(&engine, "blocked", &[]);
    register(&engine, &blocked, SOURCE, json!([])).await;
    let denial = observe(
        &engine,
        &creator,
        &mut replies,
        SOURCE,
        ObserverState::Error,
    )
    .await
    .unwrap();
    assert_eq!(denial.code, "FX_DENIED");
    assert_eq!(denial.details.unwrap()["function_id"], SOURCE);
    assert!(engine.observers.get(OBSERVER).is_none());

    assert!(
        observe(
            &engine,
            &creator,
            &mut replies,
            ON_WORKERS_CHANGED,
            ObserverState::Pending
        )
        .await
        .is_none()
    );
    assert_fx_pending(&engine);
    release.send(()).unwrap();
    let mut sink = publishing.await.unwrap();
    assert_state(&engine, ObserverState::Active);
    emit(&engine, ON_WORKERS_CHANGED);
    assert_eq!(test_support::next(&mut sink).await["worker_id"], "test");
}

#[tokio::test]
async fn creation_rejects_an_exposed_target_whose_publication_produced_no_evidence() {
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    tier(&engine, &creator, json!([]));
    register_engine_event_sources(&engine);
    // A graph callback can finish without evidence (e.g. a stale worker claim).
    engine
        .functions
        .set_observer_listener(Arc::new(|_, _, _, handler| {
            crate::function::FunctionsRegistry::finish_fx_publication(handler);
        }));
    let _sink = test_support::capture(&engine, TARGET);
    let error = observe(
        &engine,
        &creator,
        &mut replies,
        ON_WORKERS_CHANGED,
        ObserverState::Error,
    )
    .await
    .unwrap();
    assert_eq!(error.code, "FX_DENIED");
    assert!(engine.observers.get(OBSERVER).is_none());
}

#[tokio::test]
async fn a_known_denial_is_not_hidden_by_the_other_endpoint_being_missing() {
    for (source_present, denied_function) in [(true, SOURCE), (false, TARGET)] {
        let engine = Arc::new(Engine::new());
        let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
        let (host, _socket) = worker(&engine, "denied", &[]);
        tier(&engine, &creator, json!([]));
        register(
            &engine,
            &host,
            denied_function,
            json!([{"kind":"write", "name":"denied:events"}]),
        )
        .await;
        let error = observe(
            &engine,
            &creator,
            &mut replies,
            SOURCE,
            ObserverState::Error,
        )
        .await
        .unwrap();
        assert_eq!(error.code, "FX_DENIED", "source present: {source_present}");
        assert_eq!(error.details.unwrap()["function_id"], denied_function);
        assert!(engine.observers.get(OBSERVER).is_none());
    }
}

#[tokio::test]
async fn a_tiered_observer_rejects_an_event_without_valid_producer_evidence() {
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    let (host, mut source_rx) = worker(&engine, "alpha", &[]);
    let (invoker, mut invoker_rx) = worker(&engine, "invoker", &[]);
    tier(&engine, &creator, json!(["alpha"]));
    register(&engine, &host, SOURCE, json!([])).await;
    let mut sink = test_support::capture(&engine, TARGET);
    observe(
        &engine,
        &creator,
        &mut replies,
        SOURCE,
        ObserverState::Active,
    )
    .await;

    // A synthetic engine emission for a worker-owned key has no proven producer.
    emit(&engine, SOURCE);
    wait_until(|| denied(&engine)).await;
    // Control: a call actually delivered to that worker is separately authorized.
    routed(
        &engine,
        &invoker,
        &mut invoker_rx,
        &host,
        &mut source_rx,
        "verified",
    )
    .await;
    assert_eq!(test_support::next(&mut sink).await, "verified");
}

async fn routed(
    engine: &Engine,
    invoker: &WorkerConnection,
    replies: &mut mpsc::Receiver<Outbound>,
    host: &WorkerConnection,
    socket: &mut mpsc::Receiver<Outbound>,
    payload: &str,
) {
    let request = Uuid::new_v4();
    send(engine, invoker, json!({"type":"invokefunction", "function_id":SOURCE, "invocation_id":request, "data":payload})).await;
    let Message::InvokeFunction {
        invocation_id: Some(execution),
        ..
    } = next(socket).await
    else {
        panic!("expected a routed source call");
    };
    send(engine, host, json!({"type":"invocationresult", "function_id":SOURCE, "invocation_id":execution, "result":true, "matched":[OBSERVER]})).await;
    assert!(
        matches!(next(replies).await, Message::InvocationResult { invocation_id, error: None, .. } if invocation_id == request)
    );
}

#[tokio::test]
async fn a_call_in_flight_before_the_first_tier_keeps_its_allowed_producer() {
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    let (host, mut socket) = worker(&engine, "alpha", &[]);
    let (invoker, mut invoker_rx) = worker(&engine, "invoker", &[]);
    register(&engine, &host, SOURCE, json!([])).await;
    let mut sink = test_support::capture(&engine, TARGET);
    observe(
        &engine,
        &creator,
        &mut replies,
        SOURCE,
        ObserverState::Active,
    )
    .await;

    let request = Uuid::new_v4();
    send(&engine, &invoker, json!({"type":"invokefunction", "function_id":SOURCE, "invocation_id":request, "data":"before-tier"})).await;
    let Message::InvokeFunction {
        invocation_id: Some(execution),
        ..
    } = next(&mut socket).await
    else {
        panic!("expected the source to receive the call before tier installation");
    };
    tier(&engine, &creator, json!(["alpha"]));
    send(&engine, &host, json!({"type":"invocationresult", "function_id":SOURCE, "invocation_id":execution, "result":true})).await;
    assert!(
        matches!(next(&mut invoker_rx).await, Message::InvocationResult { invocation_id, error: None, .. } if invocation_id == request)
    );
    assert_eq!(test_support::next(&mut sink).await, "before-tier");
}

#[tokio::test]
async fn queued_remote_activation_checks_marked_fields_and_ships_the_original_json() {
    const LEAF: &str = "test::callback";
    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    let (source, _reports) = worker(&engine, "producer", &[]);
    let (target, mut sink) = worker(&engine, "sink", test_support::FX_DELIVERY);
    let _leaf = test_support::capture(&engine, LEAF);
    register(&engine, &source, SOURCE, json!([])).await;
    let publication = test_support::publish_fx(
        &engine,
        &target,
        &mut sink,
        registration(
            TARGET,
            json!([]),
            Some(json!({
                "type":"object", "required":["cfg"], "properties":{
                    "cfg":{"type":"object", "required":["cb"], "properties":{
                        "cb":{"type":"string", "x-iii-function-ref":true}
                    }}
                }
            })),
        ),
    )
    .await;
    observe(
        &engine,
        &creator,
        &mut replies,
        SOURCE,
        ObserverState::Active,
    )
    .await;

    async fn report(engine: &Engine, source: &WorkerConnection, input: &str) {
        let frame = format!(
            r#"{{"type":"invocationsobserved","items":[{{
            "function_id":"{SOURCE}", "invocation_id":"{}", "matched":["{OBSERVER}"],
            "status":"success", "started_at_ms":1, "duration_ms":0, "input":{input}
        }}]}}"#,
            Uuid::new_v4()
        );
        let message = Message::from_frame(&frame).unwrap();
        engine.router_msg(source, &message).await.unwrap();
    }

    async fn encoded(rx: &mut mpsc::Receiver<Outbound>, original: &str, publication: Uuid) -> Uuid {
        let Outbound::Invoke {
            invocation_id: Some(id),
            frame,
        } = tokio::time::timeout(WAIT, rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected an encoded observer activation");
        };
        let frame = frame.into_text();
        assert!(frame.contains(&format!(r#""data":{original}"#)), "{frame}");
        assert!(frame.contains(r#""fx_context":"#), "{frame}");
        assert!(frame.contains(&format!(r#""publication_id":"{publication}""#)));
        id
    }

    // A supplied wrong-typed reference is not the earlier valid value or an
    // omitted key, even when its spelling uses a JSON escape.
    report(
        &engine,
        &source,
        r#"{"cfg":{"cb":"test::callback","\u0063b":1e9999}}"#,
    )
    .await;
    for (i, invalid) in [
        r#"{"cfg":{}}"#,
        r#"{"cfg":null}"#,
        r#"{"cfg":{"cb":"test::missing"}}"#,
    ]
    .into_iter()
    .enumerate()
    {
        report(&engine, &source, invalid).await;
        wait_until(|| {
            engine
                .observers
                .get(OBSERVER)
                .unwrap()
                .failure_snapshot()
                .get("FX_DENIED")
                == Some(&((i + 2) as u64))
        })
        .await;
    }
    assert!(sink.try_recv().is_err());

    let first = r#"{"cfg":{"cb":"test::callback"}, "n": 1e9999}"#;
    let big = "x".repeat(9 * 1024 * 1024);
    let second = format!(r#"{{"unrelated":"{big}", "cfg": {{"cb": "test::callb\u0061ck"}}}}"#);
    assert!(serde_json::from_str::<Value>(first).is_err());
    report(&engine, &source, first).await;
    let first_id = encoded(&mut sink, first, publication).await;
    report(&engine, &source, &second).await;
    wait_until(|| engine.observers.in_flight(OBSERVER) == Some((1, 1))).await;
    assert!(engine.observers.queued_bytes_for_test() >= second.len());
    send(&engine, &target, json!({"type":"invocationresult", "invocation_id":first_id, "function_id":TARGET, "result":true})).await;
    let second_id = encoded(&mut sink, &second, publication).await;
    send(&engine, &target, json!({"type":"invocationresult", "invocation_id":second_id, "function_id":TARGET, "result":true})).await;
    wait_until(|| engine.observers.in_flight(OBSERVER) == Some((0, 0))).await;
    assert_eq!(engine.observers.queued_bytes_for_test(), 0);
    assert_eq!(
        engine
            .observers
            .get(OBSERVER)
            .unwrap()
            .failure_snapshot()
            .get("FX_DENIED"),
        Some(&4)
    );
}

#[tokio::test]
async fn a_missing_ordinary_target_remains_unavailable_when_fx_is_enabled_elsewhere() {
    use crate::observer::dispatch::ObserverCall;

    let engine = Arc::new(Engine::new());
    let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
    let (source, _socket) = worker(&engine, "producer", &[]);
    register(&engine, &source, SOURCE, json!([])).await;
    let _sink = test_support::capture(&engine, TARGET);
    engine
        .router_msg(
            &source,
            &registration("test::unrelated", json!([]), Some(Value::Null)),
        )
        .await
        .unwrap();
    observe(
        &engine,
        &creator,
        &mut replies,
        SOURCE,
        ObserverState::Active,
    )
    .await;

    // The router can miss the target before the unregister callback has
    // moved the observer to Pending. Model that exact gap.
    engine
        .functions
        .set_observer_listener(Arc::new(|_, _, _, _| {}));
    engine.functions.remove(DEFAULT_NAMESPACE, TARGET);
    let result = engine
        .observers
        .observer_call(
            &source,
            ObserverCall {
                invocation_id: Some(Uuid::new_v4()),
                data: Value::Null,
                caller: None,
                observe_depth: None,
                activation: crate::protocol::Activation {
                    observer_id: OBSERVER.into(),
                    activation_id: None,
                },
                traceparent: None,
                baggage: None,
                fire_and_forget: false,
                attempt: None,
            },
        )
        .await;
    assert_eq!(result.unwrap_err().code, "function_not_found");
    emit(&engine, SOURCE);
    let observer = engine.observers.get(OBSERVER).unwrap();
    wait_until(|| observer.failure_snapshot().get("TARGET_UNAVAILABLE") == Some(&2)).await;
    assert_eq!(observer.failure_snapshot().get("FX_DENIED"), None);
}

/// An observer calls the queue provider with the input of its source, or with the data of the host
/// of its source.
#[tokio::test]
async fn an_observer_of_the_queue_provider_checks_the_function_of_the_job() {
    use crate::observer::dispatch::ObserverCall;
    const PROVIDER: &str = crate::engine::ENQUEUE_PROVIDER_FUNCTION_ID;

    let engine = Arc::new(Engine::new());
    let features = [test_support::CAPTURE_ONLY, test_support::FX_DELIVERY].concat();
    let (creator, mut replies) = worker(&engine, "viewer", &features);
    let (source, _reports) = worker(&engine, "producer", &[]);
    let (orders, mut published) = worker(&engine, "orders", test_support::FX_DELIVERY);
    let (queue, mut jobs) = worker(&engine, "queue", test_support::FX_DELIVERY);
    register(&engine, &source, SOURCE, json!([])).await;
    let effect = |kind: &str, name: &str| json!([{"kind":kind,"name":name}]);
    let mut each = registration("orders::each", json!([]), None);
    if let Message::RegisterFunction { request_format, .. } = &mut each {
        *request_format = Some(json!({"type":"object","properties":{
            "cb":{"type":"string","x-iii-function-ref":true}
        }}));
    }
    for message in [
        each,
        registration("orders::get", effect("read", "orders:Orders"), None),
        registration("orders::create", effect("write", "orders:Orders"), None),
    ] {
        test_support::publish_fx(&engine, &orders, &mut published, message).await;
    }
    let private = |id: &str| {
        let mut message = registration(id, json!([]), None);
        if let Message::RegisterFunction { private, .. } = &mut message {
            *private = true;
        }
        message
    };
    let own = private("viewer::private");
    test_support::publish_fx(&engine, &creator, &mut replies, own).await;
    let hidden = private("producer::private");
    engine.router_msg(&source, &hidden).await.unwrap();
    let provider = registration(PROVIDER, effect("write", "queue:Jobs"), None);
    test_support::publish_fx(&engine, &queue, &mut jobs, provider).await;
    let grants = json!({"read":"all","write":["queue:Jobs"],"connects":"all"});
    tier_effects(&engine, &creator, grants);
    let mut req = test_support::request(OBSERVER, SOURCE, PROVIDER, None);
    req.source.raw_input = true;
    req.max_in_flight = Some(1);
    engine.observers.observe(&engine, &creator, req).await;
    observe_result(&mut replies, ObserverState::Active).await;

    let job = |id: &str, data: Value| json!({"queue":"orders","function_id":id,"data":data});
    let refused = [
        (job("orders::create", json!({})), "orders::create"),
        (
            job("orders::each", json!({"cb":"orders::create"})),
            "orders::each",
        ),
        (
            job(PROVIDER, job("orders::create", json!({}))),
            "orders::create",
        ),
        (
            json!({"queue":"orders","function_id":"orders::get","namespace":""}),
            PROVIDER,
        ),
        (json!({"queue":"orders"}), PROVIDER),
    ];
    let host_call = |input: &Value| ObserverCall {
        invocation_id: Some(Uuid::new_v4()),
        data: input.clone(),
        caller: None,
        observe_depth: None,
        activation: crate::protocol::Activation {
            observer_id: OBSERVER.into(),
            activation_id: None,
        },
        traceparent: None,
        baggage: None,
        fire_and_forget: false,
        attempt: None,
    };
    let arrives = async |jobs: &mut mpsc::Receiver<Outbound>, input: &Value| {
        let call = tokio::time::timeout(WAIT, jobs.recv()).await;
        let Ok(Some(Some(Message::InvokeFunction {
            invocation_id: Some(id),
            data,
            ..
        }))) = call.map(|outbound| outbound.map(Outbound::into_message))
        else {
            panic!("expected a call of the provider for {input}")
        };
        assert_eq!(data["function_id"], input["function_id"]);
        id
    };
    let answer = async |id: Uuid| {
        let result = json!({"type":"invocationresult", "invocation_id":id,
            "function_id":PROVIDER, "result":true});
        send(&engine, &queue, result).await;
    };
    let observer = engine.observers.get(OBSERVER).unwrap();
    let mut denials = 0;
    for (input, named) in &refused {
        report_input(&engine, &source, input).await;
        denials += 1;
        wait_until(|| observer.failure_snapshot().get("FX_DENIED") == Some(&denials)).await;
        let call = engine.observers.observer_call(&source, host_call(input));
        let result = call.await;
        let error = result.unwrap_err();
        assert_eq!(error.code, "FX_DENIED", "{input}");
        assert!(error.message.contains(named), "{}", error.message);
        denials += 1;
    }
    // The observer calls for its creator: a private function of the host of the source is closed.
    let hidden = job("producer::private", json!({}));
    let call = engine.observers.observer_call(&source, host_call(&hidden));
    assert_eq!(call.await.unwrap_err().code, "FORBIDDEN");
    assert!(jobs.try_recv().is_err());

    for input in [
        job("orders::get", json!({})),
        job("orders::each", json!({"cb":"orders::get"})),
        job(PROVIDER, job("orders::get", json!({}))),
        job("viewer::private", json!({})),
        json!({"queue":"orders","function_id":"orders::get","namespace":null}),
    ] {
        let call = engine.observers.observer_call(&source, host_call(&input));
        let answered = async { answer(arrives(&mut jobs, &input).await).await };
        let (result, ()) = tokio::join!(call, answered);
        assert_eq!(result.unwrap(), Some(json!(true)));
        report_input(&engine, &source, &input).await;
        answer(arrives(&mut jobs, &input).await).await;
        wait_until(|| engine.observers.in_flight(OBSERVER) == Some((0, 0))).await;
    }
    assert_eq!(observer.failure_snapshot().get("FX_DENIED"), Some(&denials));

    // The second event waits behind the first. The function has another effect then.
    let input = job("orders::get", json!({}));
    report_input(&engine, &source, &input).await;
    let first = arrives(&mut jobs, &input).await;
    report_input(&engine, &source, &input).await;
    let writes = registration("orders::get", effect("write", "orders:Orders"), None);
    test_support::publish_fx(&engine, &orders, &mut published, writes).await;
    answer(first).await;
    denials += 1;
    wait_until(|| observer.failure_snapshot().get("FX_DENIED") == Some(&denials)).await;
    assert!(jobs.try_recv().is_err());
}

async fn report_input(engine: &Engine, source: &WorkerConnection, input: &Value) {
    let item = json!({
        "function_id":SOURCE, "invocation_id":Uuid::new_v4(), "matched":[OBSERVER],
        "status":"success", "started_at_ms":1, "duration_ms":0, "input":input
    });
    let frame = json!({"type":"invocationsobserved","items":[item]}).to_string();
    let message = Message::from_frame(&frame).unwrap();
    engine.router_msg(source, &message).await.unwrap();
}

#[tokio::test]
async fn a_same_owner_policy_replacement_revokes_then_restores_local_dispatch() {
    let engine = Arc::new(Engine::new());
    let mut features = test_support::CURRENT_SDK.to_vec();
    features.push(crate::protocol::FEATURE_FX_PUBLICATION_V1);
    let (owner, mut socket) = worker(&engine, "owner", &features);
    let mut previous = 0;
    for (bound, expected) in [(false, true), (true, false), (false, true)] {
        let attempt = Uuid::new_v4();
        let mut frame = registration(TARGET, json!([]), bound.then_some(Value::Null));
        let Message::RegisterFunction { publication_id, .. } = &mut frame else {
            unreachable!()
        };
        *publication_id = Some(attempt);
        engine.router_msg(&owner, &frame).await.unwrap();
        let Message::FunctionRegistered {
            publication_id,
            revision,
            local_dispatch,
            ..
        } = next(&mut socket).await
        else {
            panic!("expected an acknowledgement for the replacement");
        };
        assert_eq!(publication_id, Some(attempt));
        assert!(revision > previous);
        assert_eq!(local_dispatch, expected);
        previous = revision;
    }
}

#[derive(Clone, Copy, Debug)]
enum Producer {
    LegacyRouted,
    V2Routed,
    V2Report,
}

#[tokio::test]
async fn a_queued_event_keeps_its_actual_producer_through_an_owner_round_trip() {
    for mode in [
        Producer::LegacyRouted,
        Producer::V2Routed,
        Producer::V2Report,
    ] {
        let engine = Arc::new(Engine::new());
        let (creator, mut replies) = worker(&engine, "viewer", test_support::CAPTURE_ONLY);
        let (alpha, mut a_rx) = worker(&engine, "alpha", &[]);
        let (beta, mut b_rx) = worker(
            &engine,
            "beta",
            match mode {
                Producer::LegacyRouted => &[],
                _ => test_support::CURRENT_SDK,
            },
        );
        let (invoker, mut invoker_rx) = worker(&engine, "invoker", &[]);
        register(&engine, &alpha, SOURCE, json!([])).await;
        let gate = Arc::new(Notify::new());
        let (inputs, mut received) = mpsc::unbounded_channel::<Value>();
        engine.register_function_handler(
            RegisterFunctionRequest {
                function_id: TARGET.into(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
            Handler::new({
                let gate = gate.clone();
                move |input: Value| {
                    let inputs = inputs.clone();
                    let gate = gate.clone();
                    async move {
                        let block = input == "block";
                        inputs.send(input).unwrap();
                        if block {
                            gate.notified().await;
                        }
                        FunctionResult::Success(None)
                    }
                }
            }),
        );
        observe(
            &engine,
            &creator,
            &mut replies,
            SOURCE,
            ObserverState::Active,
        )
        .await;
        routed(
            &engine,
            &invoker,
            &mut invoker_rx,
            &alpha,
            &mut a_rx,
            "block",
        )
        .await;
        assert_eq!(test_support::next(&mut received).await, "block");

        send(
            &engine,
            &alpha,
            json!({"type":"unregisterfunction", "id":SOURCE}),
        )
        .await;
        register(&engine, &beta, SOURCE, json!([])).await;
        if !matches!(mode, Producer::LegacyRouted) {
            let Message::FunctionRegistered {
                revision,
                observers,
                ..
            } = next(&mut b_rx).await
            else {
                panic!("expected the current observer set on B's registration");
            };
            assert!(observers.iter().any(|entry| entry.id == OBSERVER));
            send(&engine, &beta, json!({"type":"observerack", "id":OBSERVER, "function_id":SOURCE, "revision":revision})).await;
        }
        assert_state(&engine, ObserverState::Active);
        match mode {
            Producer::LegacyRouted | Producer::V2Routed => routed(&engine, &invoker, &mut invoker_rx, &beta, &mut b_rx, "private").await,
            Producer::V2Report => send(&engine, &beta, json!({"type":"invocationsobserved", "items":[{
                "function_id":SOURCE, "invocation_id":Uuid::new_v4(), "matched":[OBSERVER], "status":"success",
                "input":"private", "caller":{"worker_id":alpha.id, "worker_name":"alpha"},
                "started_at_ms":1, "duration_ms":0
            }]})).await,
        }
        wait_until(|| engine.observers.in_flight(OBSERVER) == Some((1, 1))).await;

        send(
            &engine,
            &beta,
            json!({"type":"unregisterfunction", "id":SOURCE}),
        )
        .await;
        register(&engine, &alpha, SOURCE, json!([])).await;
        tier(&engine, &creator, json!(["alpha"]));
        assert_state(&engine, ObserverState::Active);
        gate.notify_one();
        wait_until(|| engine.observers.in_flight(OBSERVER) == Some((0, 0))).await;

        assert!(
            denied(&engine),
            "{mode:?}: delivery must recheck B against the current tier"
        );
        routed(
            &engine,
            &invoker,
            &mut invoker_rx,
            &alpha,
            &mut a_rx,
            "readable",
        )
        .await;
        assert_eq!(
            test_support::next(&mut received).await,
            "readable",
            "{mode:?}: B's payload escaped"
        );
    }
}
