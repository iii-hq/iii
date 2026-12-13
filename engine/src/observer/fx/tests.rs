// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

use crate::{
    engine::{Engine, EngineTrait, Handler, Outbound, RegisterFunctionRequest},
    function::FunctionResult,
    fx::WorkerFx,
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

async fn register(engine: &Engine, worker: &WorkerConnection, key: &str, effects: Value) {
    send(engine, worker, json!({"type":"registerfunction", "id":key, "effects":{"grade":"confirmed", "list":effects}})).await;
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
    let (target, mut sink) = worker(&engine, "sink", &[crate::protocol::FEATURE_FX_CONTEXT_V1]);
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

    register(
        &engine,
        &target,
        TARGET,
        json!([{"kind":"write", "name":"sink:events"}]),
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
        matches!(next(&mut sink).await, Message::InvokeFunction { function_id, .. } if function_id == TARGET)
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
