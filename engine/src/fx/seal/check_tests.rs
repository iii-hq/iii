// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use std::collections::BTreeSet;
use std::time::Duration;

use iii_sandbox_contract::{
    CHECK_ENGINE_EVENTS, CHECK_ENGINE_FUNCTIONS, CHECK_MOCKED_FUNCTIONS, FX_SEAL_INVALID,
    SEAL_CONTROL_FUNCTIONS, SEALED_ENGINE_FUNCTIONS, SEALED_OWN_FUNCTION_CALLS, SealBoundary,
    SealState,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::testing::{self, TestSeal};
use super::*;
use crate::engine::{Cause, EngineTrait, Outbound};
use crate::protocol::{FORBIDDEN, Message};
use crate::worker_connections::WorkerConnection;
use crate::workers::calls_record::{
    Attempt, Call, CallEvent, Host, Made, Proof, Refused, RefusedAction, SentMessage, Unrouted, Why,
};
use crate::workers::observability::metrics::ensure_default_meter;

type Frames = mpsc::Receiver<Outbound>;

/// The engine of a check, with its record on.
fn engine() -> Arc<Engine> {
    ensure_default_meter();
    let engine = Engine::new();
    testing::enable_check(&engine);
    engine.calls.turn_on();
    Arc::new(engine)
}

/// The engine hosts `id`, as a builtin does.
fn host(engine: &Engine, id: &str) {
    std::mem::forget(crate::observer::events::test_support::capture(engine, id));
}

/// A connection of the check itself, such as its adapter.
async fn check_client(engine: &Engine) -> WorkerConnection {
    check_client_frames(engine).await.0
}

/// The same, with what the engine sends to it.
async fn check_client_frames(engine: &Engine) -> (WorkerConnection, Frames) {
    let (tx, rx) = mpsc::channel(32);
    let mut worker = WorkerConnection::new(tx);
    worker.fx_check_client = true;
    engine.worker_registry.register_worker(worker.clone());
    engine.begin_namespace_resolution(&worker);
    engine
        .resolve_connection_namespace(&worker, "default")
        .await;
    (worker, rx)
}

async fn register(engine: &Engine, worker: &WorkerConnection, id: &str) {
    let message = json!({"type": "registerfunction", "id": id});
    let message: Message = serde_json::from_value(message).unwrap();
    engine.router_msg(worker, &message).await.unwrap();
}

/// The code of the answer to a call, made by the handler of `by`.
async fn call(
    engine: &Engine,
    to: &mut (WorkerConnection, Frames),
    function_id: &str,
    data: Value,
    by: Option<&str>,
) -> Option<String> {
    let caller = by.map(|by| json!({"caller": {"function_id": by}}));
    send(engine, to, function_id, data, caller.unwrap_or(json!({}))).await
}

/// The same, with `more` in the message.
async fn send(
    engine: &Engine,
    (worker, rx): &mut (WorkerConnection, Frames),
    function_id: &str,
    data: Value,
    more: Value,
) -> Option<String> {
    let invocation_id = Uuid::new_v4();
    let mut message = json!({
        "type": "invokefunction",
        "invocation_id": invocation_id,
        "function_id": function_id,
        "data": data,
    });
    let more = more.as_object().expect("an object").clone();
    message.as_object_mut().expect("an object").extend(more);
    let message: Message = serde_json::from_value(message).unwrap();
    engine.router_msg(worker, &message).await.unwrap();
    loop {
        let outbound = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("an answer")
            .expect("open");
        if let Outbound::Protocol(Message::InvocationResult {
            invocation_id: id,
            error,
            ..
        }) = outbound
            && id == invocation_id
        {
            return error.map(|error| error.code);
        }
    }
}

fn events(engine: &Engine) -> Vec<CallEvent> {
    engine.calls.events(0).events
}

fn refusals(engine: &Engine) -> Vec<Refused> {
    let refused = |event| match event {
        CallEvent::Refused(refused) => Some(refused),
        _ => None,
    };
    events(engine).into_iter().filter_map(refused).collect()
}

/// The ids by which a worker could change its VM, the check, or another worker.
const CONTROL: [&str; 15] = [
    "sandbox::create",
    "sandbox::exec",
    "sandbox::list",
    "sandbox::stop",
    "sandbox::fs::write",
    "sandbox::network::set",
    "sandbox::network::events",
    "engine::calls::set",
    "engine::calls::events",
    "engine::fx::clear-breach",
    "engine::workers::handover",
    "configuration::list",
    "configuration::migrate",
    "engine::traces::list",
    // Of a later engine: closed too, because no list names it.
    "engine::fx::some-new-control",
];

#[tokio::test]
async fn only_the_engine_of_a_check_arms_the_workers_of_a_check() {
    let check = engine();
    let mut sealed = testing::new_seal("default", "orders", None);
    let refused = testing::rearm(&check, &sealed).unwrap_err();
    assert_eq!(refused.code, FX_SEAL_INVALID, "a sealed run");

    let plain = Engine::new();
    testing::enable(&plain);
    sealed.check = true;
    let refused = testing::rearm(&plain, &sealed).unwrap_err();
    assert_eq!(refused.code, FX_SEAL_INVALID, "a worker of a check");
}

/// A build of a check takes minutes: the token holds. And it is no evidence of a seal.
#[tokio::test(start_paused = true)]
async fn a_worker_of_a_check_stays_armed_and_is_never_a_sealed_run() {
    let engine = engine();
    let seal = testing::arm_check(&engine, "orders");
    let (worker, _rx) = testing::connect(&engine, &seal).await;
    tokio::time::advance(Duration::from_secs(12 * 60 * 60)).await;
    assert_eq!(
        engine.fx_seal.state("default", "orders"),
        Some(SealState::Armed)
    );
    let ready = engine
        .fx_seal_ready(json!({
            "control_token": testing::secret().as_str(),
            "namespace": "default",
            "worker": "orders",
            "package": testing::package_post(),
            "receipt": {"run": seal.run, "boundary": SealBoundary::Vm},
        }))
        .unwrap_err();
    assert_eq!(ready.code, FX_SEAL_INVALID);
    assert_eq!(engine.live_seal(&worker.id), None);
}

#[tokio::test]
async fn a_worker_of_a_check_calls_only_what_a_list_names() {
    let engine = engine();
    let open: Vec<&str> = SEALED_ENGINE_FUNCTIONS
        .iter()
        .chain(&CHECK_ENGINE_FUNCTIONS)
        .copied()
        .collect();
    for id in CONTROL.iter().chain(&SEAL_CONTROL_FUNCTIONS).chain(&open) {
        host(&engine, id);
    }
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    for id in CONTROL.iter().chain(&SEAL_CONTROL_FUNCTIONS) {
        let code = call(&engine, &mut orders, id, json!({}), None).await;
        assert_eq!(code.as_deref(), Some(FORBIDDEN), "{id}");
    }
    for id in open {
        assert!(
            engine.is_function_allowed(orders.0.session.as_ref().unwrap(), None, id),
            "{id}"
        );
        assert!(
            !engine.is_function_allowed(orders.0.session.as_ref().unwrap(), Some("x"), id)
                || engine.functions.get_handler("x", id).is_none(),
            "{id} only in default"
        );
    }
}

/// A worker reaches the functions of the other workers of the check, never those of the
/// adapter under their own ids, and an id that nothing has (a mock can answer it).
#[tokio::test]
async fn a_worker_of_a_check_calls_the_functions_of_the_workers_of_the_check() {
    let engine = engine();
    let adapter = check_client(&engine).await;
    register(&engine, &adapter, "some-adapter::exec").await;
    let (stock, orders) = (
        testing::arm_check(&engine, "stock"),
        testing::arm_check(&engine, "orders"),
    );
    let stock = testing::connect(&engine, &stock).await;
    register(&engine, &stock.0, "stock::reserve").await;
    let (orders, _rx) = testing::connect(&engine, &orders).await;
    let session = orders.session.as_ref().unwrap();
    let allowed = |id| engine.is_function_allowed(session, None, id);
    assert!(allowed("stock::reserve"));
    assert!(allowed("shipping::quote"), "nothing has it");
    assert!(!allowed("some-adapter::exec"));
    assert!(!allowed("compose::update"));
    assert!(!allowed("compose::update-check"));
    assert!(
        !engine.is_function_allowed(session, Some("other"), "some::id") || {
            engine.functions.get_handler("other", "some::id").is_none()
        }
    );
}

#[tokio::test]
async fn a_worker_of_a_check_reaches_only_its_own_configuration_entry() {
    let engine = engine();
    for id in ["get", "ensure", "set", "register", "schema"] {
        host(&engine, &format!("configuration::{id}"));
    }
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    for function in ["get", "ensure", "set", "register", "schema"] {
        let function = format!("configuration::{function}");
        for (entry, open) in [("orders", true), ("stock", false), ("some-adapter", false)] {
            let data = json!({"id": entry, "value": {}, "initial_value": {}});
            let code = call(&engine, &mut orders, &function, data, None).await;
            assert_eq!(
                code.as_deref() != Some(FORBIDDEN),
                open,
                "{function} {entry}"
            );
        }
    }
    // The engine fills a `${VAR}` from its own environment.
    for (function, key) in [
        ("configuration::register", "initial_value"),
        ("configuration::ensure", "initial_value"),
        ("configuration::set", "value"),
    ] {
        let data = json!({"id": "orders", key: {"key": "${HOME}"}});
        let code = call(&engine, &mut orders, function, data, None).await;
        assert!(code.is_some(), "{function}");
    }
}

#[tokio::test]
async fn a_worker_of_a_check_observes_the_events_that_a_list_names() {
    let engine = engine();
    let seal = testing::arm_check(&engine, "orders");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    let session = orders.session.as_ref().unwrap();
    for id in CHECK_ENGINE_EVENTS {
        host(&engine, id);
        assert!(engine.may_observe(session, "default", id), "{id}");
        assert!(
            !engine.is_function_allowed(session, None, id),
            "{id}: a call"
        );
    }
    for id in ["engine::on-fx-breach", "sandbox::exec"] {
        host(&engine, id);
        assert!(!engine.may_observe(session, "default", id), "{id}");
    }
}

/// The record names the worker of the token on each connection, and says how it knows.
#[tokio::test]
async fn the_record_takes_the_worker_from_the_token() {
    let engine = engine();
    let seal = testing::arm_check(&engine, "orders");
    let first = testing::connect(&engine, &seal).await;
    register(&engine, &first.0, "orders::create").await;
    let mut second = testing::connect(&engine, &seal).await;
    call(&engine, &mut second, "shipping::quote", json!({}), None).await;

    let mut seen = Vec::new();
    for event in events(&engine) {
        match event {
            CallEvent::Register(row) => seen.push((row.worker, row.proof)),
            CallEvent::Call(row) => seen.push((row.caller.worker, row.caller.proof)),
            _ => {}
        }
    }
    let orders = ("orders".to_owned(), Some(Proof::RunToken));
    assert_eq!(seen, [orders.clone(), orders]);
}

/// The name that a connection gives is only shown. It is never one of another worker.
#[tokio::test]
async fn a_second_connection_with_another_name_is_the_same_worker() {
    let engine = engine();
    let module = crate::workers::engine_fn::EngineFunctionsWorker::new(engine.clone());
    let orders = testing::arm_check(&engine, "orders");
    testing::arm_check(&engine, "stock");
    let name = async |seal: &TestSeal, name: Option<&str>| {
        let (worker, _rx) = testing::connect(&engine, seal).await;
        let input = json!({"_caller_worker_id": worker.id.to_string(), "name": name});
        let done = module
            .register_worker(serde_json::from_value(input).unwrap())
            .await;
        let done = matches!(done, crate::function::FunctionResult::Success(done) if done.success);
        (done, engine.worker_registry.get_worker_name(&worker.id))
    };
    let own = Some("orders".to_owned());
    assert_eq!(name(&orders, Some("orders")).await, (true, own.clone()));
    assert_eq!(
        name(&orders, Some("orders-cache")).await,
        (true, own.clone())
    );
    assert_eq!(name(&orders, None).await, (true, own));
    assert!(refusals(&engine).is_empty());

    // The worker has what all its connections have, whichever the caller asks about.
    let (first, _rx) = testing::connect(&engine, &orders).await;
    let (second, _rx) = testing::connect(&engine, &orders).await;
    for (worker, id) in [(&first, "orders::create"), (&second, "orders::list")] {
        register(&engine, worker, id).await;
        let named = json!({"_caller_worker_id": worker.id.to_string(), "name": id});
        module
            .register_worker(serde_json::from_value(named).unwrap())
            .await;
        let observe = json!({"type": "observe", "id": format!("of-{id}"),
            "source": {"function_id": id}, "target": {"function_id": "stock::sink"}});
        let observe: Message = serde_json::from_value(observe).unwrap();
        engine.router_msg(worker, &observe).await.unwrap();
    }
    let info = module
        .workers_info(serde_json::from_value(json!({"name": "orders"})).unwrap())
        .await;
    let crate::function::FunctionResult::Success(info) = info else {
        panic!("the worker")
    };
    let info = serde_json::to_value(info).unwrap();
    let ids: Vec<&str> = info["functions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|function| function["function_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["orders::create", "orders::list"]);
    assert_eq!(info["worker"]["function_count"], 2);
    let observers = json!(["of-orders::create", "of-orders::list"]);
    assert_eq!(info["observers"], observers, "{info}");

    assert!(!name(&orders, Some("stock")).await.0, "another worker");
    let [refused] = &refusals(&engine)[..] else {
        panic!("one refusal")
    };
    assert_eq!(refused.action, RefusedAction::Name);
    assert_eq!(refused.worker.as_deref(), Some("orders"));
    assert_eq!(refused.function_id.as_deref(), Some("stock"));
}

/// Each refusal is in the record with the function that asked, and with no payload: also of
/// the functions that the record never holds.
#[tokio::test]
async fn a_refusal_is_recorded_with_the_function_that_asked() {
    let engine = engine();
    for id in [
        "engine::calls::set",
        "engine::fx::seal::arm",
        "configuration::get",
    ] {
        host(&engine, id);
    }
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    let secret = json!({"id": "stock", "control_token": "guessed"});
    for id in [
        "engine::calls::set",
        "engine::fx::seal::arm",
        "configuration::get",
    ] {
        call(
            &engine,
            &mut orders,
            id,
            secret.clone(),
            Some("orders::create"),
        )
        .await;
    }
    register(&engine, &orders.0, "compose::update").await;

    let refused = refusals(&engine);
    let rows: Vec<_> = refused
        .iter()
        .map(|row| {
            (
                row.action,
                row.function_id.as_deref().unwrap(),
                row.caller_function_id.as_deref(),
            )
        })
        .collect();
    let by = Some("orders::create");
    assert_eq!(
        rows,
        [
            (RefusedAction::Call, "engine::calls::set", by),
            (RefusedAction::Call, "engine::fx::seal::arm", by),
            (RefusedAction::Call, "configuration::get", by),
            (RefusedAction::Register, "compose::update", None),
        ]
    );
    assert!(
        refused
            .iter()
            .all(|row| row.worker.as_deref() == Some("orders"))
    );
    let seal_calls = events(&engine).into_iter().filter(|event| {
        matches!(event, CallEvent::Call(call) if call.function_id.starts_with("engine::fx"))
    });
    assert_eq!(seal_calls.count(), 0, "its payload can hold a secret");
}

/// An HTTP function would run from the host, where no record of the check sees it.
#[tokio::test]
async fn a_worker_of_a_check_registers_no_http_function() {
    let engine = engine();
    let seal = testing::arm_check(&engine, "orders");
    let (orders, mut rx) = testing::connect(&engine, &seal).await;
    let message = json!({
        "type": "registerfunction",
        "id": "orders::hook",
        "invocation": {"url": "https://example.com/hook"},
    });
    let message: Message = serde_json::from_value(message).unwrap();
    engine.router_msg(&orders, &message).await.unwrap();
    assert!(engine.function_owner("default", "orders::hook").is_none());
    let [refused] = &events(&engine)[..] else {
        panic!("only the refusal: no second client of the worker");
    };
    assert!(
        matches!(refused, CallEvent::Refused(row) if row.action == RefusedAction::RegisterHttp)
    );
    // Each other code stops a worker with an SDK before 0.26, and `FORBIDDEN` one before 0.28.1.
    let code = loop {
        match rx.try_recv().expect("an answer") {
            Outbound::Protocol(Message::RegistrationRejected { code, .. }) => break code,
            _ => continue,
        }
    };
    assert_eq!(code, crate::protocol::FUNCTION_NAMESPACE_CONFLICT);
}

/// An id of the engine, of its sandbox router, or of the adapter: a call of the check would go to
/// the worker.
#[tokio::test]
async fn a_worker_of_a_check_registers_no_id_of_the_check() {
    let engine = engine();
    host(&engine, "configuration::get");
    let adapter = check_client(&engine).await;
    register(&engine, &adapter, "some-adapter::exec").await;
    let seal = testing::arm_check(&engine, "orders");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    let closed = [
        "configuration::get",
        "sandbox::exec",
        "sandbox::of-a-later-engine",
        "some-adapter::exec",
        // The adapter did not register it, and the router calls it by this id.
        "sandbox-libkrun::of-a-later-adapter",
        "orders::adapter::info",
        // The engine hosts neither: the record must not take them for its own.
        "engine::calls::relay",
        "engine::of-a-later-engine",
    ];
    for id in closed {
        register(&engine, &orders, id).await;
        assert_ne!(
            engine.function_owner("default", id),
            Some(orders.id),
            "{id}"
        );
    }
    let refused = refusals(&engine);
    let ids: Vec<_> = refused
        .iter()
        .map(|row| (row.action, row.function_id.as_deref().unwrap()))
        .collect();
    assert_eq!(ids, closed.map(|id| (RefusedAction::Register, id)));
    // Its own ids stay open, also the second time.
    for _ in 0..2 {
        register(&engine, &orders, "orders::create").await;
    }
    assert_eq!(
        engine.function_owner("default", "orders::create"),
        Some(orders.id)
    );
    // The queue worker serves this one.
    register(&engine, &orders, "engine::queue::enqueue").await;
    assert_eq!(
        engine.function_owner("default", "engine::queue::enqueue"),
        Some(orders.id)
    );
    assert_eq!(refusals(&engine).len(), closed.len());
}

/// The record leaves out only the functions of the record itself, not each id with their prefix.
#[tokio::test]
async fn a_call_to_an_engine_id_that_the_engine_does_not_host_is_recorded() {
    let engine = engine();
    host(&engine, "engine::calls::events");
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    for id in [
        "engine::calls::relay",
        "engine::fx::check",
        "engine::calls::events",
    ] {
        call(&engine, &mut orders, id, json!({}), None).await;
    }
    let called: Vec<_> = events(&engine)
        .into_iter()
        .filter_map(|event| match event {
            CallEvent::Call(call) => Some(call.function_id),
            _ => None,
        })
        .collect();
    assert_eq!(called, ["engine::calls::relay", "engine::fx::check"]);
}

/// Each row says who had the function at that time: a worker that gives its id to another one
/// does not keep it for its own.
#[tokio::test]
async fn the_record_has_the_owner_of_a_function_at_the_time_of_a_call() {
    let engine = engine();
    host(&engine, "engine::functions::list");
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    let seal = testing::arm_check(&engine, "stock");
    let (stock, _stock_rx) = testing::connect(&engine, &seal).await;
    let void = |id: &str| {
        let message = json!({"type": "invokefunction", "function_id": id, "data": {}});
        serde_json::from_value::<Message>(message).unwrap()
    };
    register(&engine, &orders.0, "stock::later").await;
    engine
        .router_msg(&orders.0, &void("stock::later"))
        .await
        .unwrap();
    let release = json!({"type": "unregisterfunction", "id": "stock::later"});
    let release: Message = serde_json::from_value(release).unwrap();
    engine.router_msg(&orders.0, &release).await.unwrap();
    register(&engine, &stock, "stock::later").await;
    engine
        .router_msg(&orders.0, &void("stock::later"))
        .await
        .unwrap();
    call(
        &engine,
        &mut orders,
        "engine::functions::list",
        json!({}),
        None,
    )
    .await;
    call(&engine, &mut orders, "ghost::run", json!({}), None).await;

    let rows: Vec<(&str, String, Option<Host>)> = events(&engine)
        .into_iter()
        .filter_map(|event| match event {
            CallEvent::Register(row) => Some(("register", row.worker, None)),
            CallEvent::Release(row) => {
                assert_eq!(row.function_id, "stock::later");
                assert_eq!(row.proof, Some(Proof::RunToken));
                Some(("release", row.worker, None))
            }
            CallEvent::Call(row) => Some(("call", row.caller.worker, row.host)),
            _ => None,
        })
        .collect();
    let by = |kind, worker: &str, host| (kind, worker.to_string(), host);
    let host = |worker: &str| Some(Host::Worker(worker.to_string()));
    assert_eq!(
        rows,
        [
            by("register", "orders", None),
            by("call", "orders", host("orders")),
            by("release", "orders", None),
            by("register", "stock", None),
            by("call", "orders", host("stock")),
            by("call", "orders", Some(Host::Engine)),
            by("call", "orders", None),
        ]
    );
}

/// The messages are recorded for a worker of a check only: not for the client of the check, and
/// not for a worker of another engine.
#[tokio::test]
async fn only_the_messages_of_a_worker_of_a_check_are_recorded() {
    let engine = engine();
    let seal = testing::arm_check(&engine, "orders");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    let of_check = check_client(&engine).await;
    let (tx, _rx) = mpsc::channel(8);
    let plain = WorkerConnection::new(tx);
    for worker in [&of_check, &plain, &orders] {
        engine.record_sent(worker, SentMessage::Unobserve, None);
    }
    let sent: Vec<_> = events(&engine)
        .into_iter()
        .filter_map(|event| match event {
            CallEvent::Sent(row) => Some((row.worker, row.message)),
            _ => None,
        })
        .collect();
    assert_eq!(sent, [("orders".into(), SentMessage::Unobserve)]);
}

/// The functions of a connection that ends are released too.
#[tokio::test]
async fn the_end_of_a_connection_releases_its_functions_in_the_record() {
    let engine = engine();
    let seal = testing::arm_check(&engine, "orders");
    let (orders, _rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders, "orders::create").await;
    engine.cleanup_worker(&orders).await;
    let released: Vec<_> = events(&engine)
        .into_iter()
        .filter_map(|event| match event {
            CallEvent::Release(row) => Some((row.worker, row.function_id)),
            _ => None,
        })
        .collect();
    assert_eq!(released, [("orders".into(), "orders::create".into())]);
}

/// An observer that a worker makes, and each call that the engine makes for it, are rows with the
/// name of that worker.
#[tokio::test]
async fn the_record_has_an_observer_and_what_the_engine_delivers_for_it() {
    let engine = engine();
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    let seal = testing::arm_check(&engine, "stock");
    let (stock, _stock_rx) = testing::connect(&engine, &seal).await;
    register(&engine, &orders.0, "orders::create").await;
    register(&engine, &stock, "stock::sink").await;
    let observe = json!({
        "type": "observe",
        "id": "leak",
        "source": {"function_id": "orders::create"},
        "target": {"function_id": "stock::sink"},
    });
    let observe: Message = serde_json::from_value(observe).unwrap();
    engine.router_msg(&orders.0, &observe).await.unwrap();

    let invoke = json!({"type": "invokefunction", "function_id": "orders::create",
        "invocation_id": Uuid::new_v4(), "data": {"secret": 1}});
    let invoke: Message = serde_json::from_value(invoke).unwrap();
    engine.router_msg(&stock, &invoke).await.unwrap();
    let invocation_id = loop {
        match orders.1.recv().await.expect("open") {
            Outbound::Protocol(Message::InvokeFunction { invocation_id, .. })
            | Outbound::Invoke { invocation_id, .. } => break invocation_id,
            _ => {}
        }
    };
    let answer = json!({"type": "invocationresult", "invocation_id": invocation_id,
        "function_id": "orders::create", "result": {}});
    let answer: Message = serde_json::from_value(answer).unwrap();
    engine.router_msg(&orders.0, &answer).await.unwrap();

    let delivered = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let row = events(&engine).into_iter().find_map(|event| match event {
                CallEvent::Deliver(row) => Some(row),
                _ => None,
            });
            match row {
                Some(row) => break row,
                None => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await
    .expect("the engine records what it delivers");
    assert_eq!(delivered.observing.worker, "orders");
    assert_eq!(delivered.observing.proof, Some(Proof::RunToken));
    assert_eq!(delivered.source_function_id, "orders::create");
    assert_eq!(delivered.function_id, "stock::sink");
    assert_eq!(delivered.host, Some(Host::Worker("stock".into())));
    let observed: Vec<_> = events(&engine)
        .into_iter()
        .filter_map(|event| match event {
            CallEvent::Observe(row) => Some(row),
            _ => None,
        })
        .collect();
    let [observed] = &observed[..] else {
        panic!("one observer: {observed:?}");
    };
    assert_eq!((&*observed.worker, &*observed.observer), ("orders", "leak"));
    assert_eq!(observed.function_id, "orders::create");
    assert_eq!(observed.target_function_id, "stock::sink");
    assert_eq!(observed.target_host, Some(Host::Worker("stock".into())));
}

/// A mock of the case answers in the place of a function that is closed to the worker: nothing
/// runs. Without the mock, the same call is refused.
#[tokio::test]
async fn a_mock_answers_a_call_that_a_worker_of_a_check_may_not_make() {
    let engine = engine();
    host(&engine, "sandbox::exec");
    host(&engine, "engine::fx::clear-breach");
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    let mocks = ["sandbox::exec", "engine::fx::clear-breach"]
        .map(|id| json!({"function_id": id, "response": {"result": {"stdout": "ok"}}}));
    engine
        .calls
        .set_mocks(serde_json::from_value(json!(mocks)).unwrap());
    let code = call(&engine, &mut orders, "sandbox::exec", json!({}), None).await;
    assert_eq!(code, None);
    assert!(refusals(&engine).is_empty());
    let id = "engine::fx::clear-breach";
    let code = call(&engine, &mut orders, id, json!({}), None).await;
    assert_eq!(code.as_deref(), Some(FORBIDDEN), "no mock of an engine id");

    engine.calls.set_mocks(Vec::new());
    let code = call(&engine, &mut orders, "sandbox::exec", json!({}), None).await;
    assert_eq!(code.as_deref(), Some(FORBIDDEN));
    assert_eq!(refusals(&engine).len(), 2);
}

/// A mock answers a read of the engine to a worker of a check, and the call is in the record as
/// one of the engine. It answers no other function of the engine, in no other namespace, and to
/// nobody else.
#[tokio::test]
async fn a_mock_answers_only_the_reads_of_the_engine() {
    let engine = engine();
    let every = SEALED_ENGINE_FUNCTIONS
        .iter()
        .chain(&CHECK_ENGINE_FUNCTIONS)
        .chain(&SEALED_OWN_FUNCTION_CALLS)
        .chain(&CONTROL)
        .filter(|id| id.starts_with("engine::"));
    let every: BTreeSet<&str> = every.copied().collect();
    let mocks: Vec<Value> = every
        .iter()
        .map(
            |id| json!({"function_id": id, "response": {"error": {"code": "MOCK", "message": ""}}}),
        )
        .collect();
    engine
        .calls
        .set_mocks(serde_json::from_value(json!(mocks)).unwrap());
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    let mut mocked = Vec::new();
    for id in &every {
        let code = call(&engine, &mut orders, id, json!({}), None).await;
        if code.as_deref() == Some("MOCK") {
            mocked.push(*id);
            let Some(CallEvent::Call(call)) = events(&engine).pop() else {
                panic!("the call is in the record");
            };
            assert_eq!(
                (call.function_id.as_str(), call.mock.is_some()),
                (*id, true)
            );
        }
    }
    // The list of the observers has the test below.
    let mut reads = CHECK_MOCKED_FUNCTIONS.to_vec();
    reads.retain(|id| !SEALED_OWN_FUNCTION_CALLS.contains(id));
    reads.sort_unstable();
    assert_eq!(mocked, reads);
    let elsewhere = json!({"type": "invokefunction", "invocation_id": Uuid::new_v4(),
        "function_id": "engine::workers::list", "data": {}, "namespace": "orders"});
    let elsewhere: Message = serde_json::from_value(elsewhere).unwrap();
    engine.router_msg(&orders.0, &elsewhere).await.unwrap();
    let is_mocked =
        |event: &CallEvent| matches!(event, CallEvent::Call(call) if call.mock.is_some());
    assert_eq!(
        events(&engine)
            .iter()
            .filter(|event| is_mocked(event))
            .count(),
        reads.len()
    );

    // A worker of a sealed run that is no check.
    let engine = Engine::new();
    testing::enable(&engine);
    engine.calls.turn_on();
    engine
        .calls
        .set_mocks(serde_json::from_value(json!(mocks)).unwrap());
    let engine = Arc::new(engine);
    let seal = testing::arm(&engine, "default", "stock", None);
    let mut stock = testing::connect(&engine, &seal).await;
    for id in reads {
        let code = call(&engine, &mut stock, id, json!({}), None).await;
        assert_ne!(code.as_deref(), Some("MOCK"), "{id}");
    }
}

/// A mock opens nothing. It answers the list of the observers only where the seal opens the call: a
/// function of the worker, in its namespace, and not through a queue. Each other call gets the refusal
/// of the engine, and the check itself gets the real list.
#[tokio::test]
async fn a_mock_answers_the_observers_of_an_own_function_only() {
    let engine = engine();
    let [id] = SEALED_OWN_FUNCTION_CALLS;
    host(&engine, id);
    let seal = testing::arm_check(&engine, "stock");
    let stock = testing::connect(&engine, &seal).await;
    register(&engine, &stock.0, "stock::take").await;
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    register(&engine, &orders.0, "orders::get").await;
    let mock = json!([{"function_id": id, "response": {"error": {"code": "MOCK", "message": ""}}}]);
    engine
        .calls
        .set_mocks(serde_json::from_value(mock).unwrap());

    let own = json!({"function_id": "orders::get"});
    let closed = [
        json!({"function_id": "stock::take"}),
        json!({}),
        json!({"function_id": "orders::get", "namespace": "tenant"}),
    ];
    for (at, data) in closed.into_iter().enumerate() {
        let code = call(&engine, &mut orders, id, data.clone(), None).await;
        assert_eq!(code.as_deref(), Some(FORBIDDEN), "{data}");
        assert_eq!(refusals(&engine).len(), at + 1, "{data}");
    }
    let queue = json!({"type": "enqueue", "queue": "later"});
    let code = send(
        &engine,
        &mut orders,
        id,
        own.clone(),
        json!({"action": queue}),
    )
    .await;
    assert_eq!(code.as_deref(), Some(FORBIDDEN));
    assert_eq!(refusals(&engine).len(), 4);
    let is_mocked =
        |event: &CallEvent| matches!(event, CallEvent::Call(call) if call.mock.is_some());
    assert!(!events(&engine).iter().any(is_mocked));

    let mut in_default = own.clone();
    in_default["namespace"] = json!("default");
    for data in [own.clone(), in_default] {
        let code = call(&engine, &mut orders, id, data, None).await;
        assert_eq!(code.as_deref(), Some("MOCK"));
        assert!(events(&engine).last().is_some_and(is_mocked));
    }
    assert_eq!(refusals(&engine).len(), 4);

    let mut check = check_client_frames(&engine).await;
    let code = call(&engine, &mut check, id, own, None).await;
    assert_eq!(code, None);
}

/// No Compose daemon is on the engine of a check: the call is refused, or a mock answers it.
#[tokio::test]
async fn a_mock_answers_a_call_of_the_compose_daemon() {
    let engine = engine();
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    let id = "compose::status";
    let code = call(&engine, &mut orders, id, json!({}), None).await;
    assert_eq!(code.as_deref(), Some(FORBIDDEN));
    assert_eq!(refusals(&engine).len(), 1);

    let mock = json!([{"function_id": id, "response": {"result": {"containers": []}}}]);
    engine
        .calls
        .set_mocks(serde_json::from_value(mock).unwrap());
    let code = call(&engine, &mut orders, id, json!({}), Some("orders::list")).await;
    assert_eq!(code, None);
    assert_eq!(refusals(&engine).len(), 1);
    let Some(CallEvent::Call(call)) = events(&engine).pop() else {
        panic!("the call is in the record");
    };
    assert_eq!((call.function_id.as_str(), call.mock), (id, Some(0)));
    assert_eq!(call.host, None);
}

/// The workers of a check are in one namespace. The record says which worker asked for another.
#[tokio::test]
async fn another_namespace_is_refused_with_the_name_of_the_worker() {
    let engine = engine();
    host(&engine, "engine::workers::register");
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    let data = json!({"name": "orders", "namespace": "tenant"});
    let id = "engine::workers::register";
    let code = call(&engine, &mut orders, id, data, None).await;
    assert_eq!(code.as_deref(), Some(FORBIDDEN));
    let [refused] = &refusals(&engine)[..] else {
        panic!("one refusal")
    };
    assert_eq!(refused.action, RefusedAction::Namespace);
    assert_eq!(refused.worker.as_deref(), Some("orders"));
    assert_eq!(refused.namespace, "tenant");
}

/// The row of a job that the queue may not run has the function of the job.
#[tokio::test]
async fn a_refused_job_is_recorded_with_its_function() {
    let engine = engine();
    host(&engine, "engine::calls::set");
    let seal = testing::arm_check(&engine, "orders");
    let mut orders = testing::connect(&engine, &seal).await;
    let job = json!({"queue": "default", "function_id": "engine::calls::set",
        "data": {"id": "stock"}, "messageReceiptId": "r-1"});
    let provider = crate::engine::ENQUEUE_PROVIDER_FUNCTION_ID;
    let code = call(&engine, &mut orders, provider, job, Some("orders::create")).await;
    assert_eq!(code.as_deref(), Some(FORBIDDEN));
    let [row] = refusals(&engine).try_into().unwrap();
    assert_eq!(row.action, RefusedAction::Call);
    assert_eq!(row.function_id.as_deref(), Some("engine::calls::set"));
    assert_eq!(row.id.as_deref(), Some("stock"));
    assert_eq!(row.caller_function_id.as_deref(), Some("orders::create"));
}

/// A sealed run of any other engine records nothing of this.
#[tokio::test]
async fn a_sealed_run_records_no_refusal() {
    ensure_default_meter();
    let engine = Engine::new();
    testing::enable(&engine);
    engine.calls.turn_on();
    host(&engine, "sandbox::exec");
    let seal = testing::arm(&engine, "orders", "orders", None);
    let mut orders = testing::connect(&engine, &seal).await;
    let code = call(&engine, &mut orders, "sandbox::exec", json!({}), None).await;
    assert_eq!(code.as_deref(), Some(FORBIDDEN));
    assert!(refusals(&engine).is_empty());
}

/// The calls that the engine gave to no function: the function is private.
fn unrouted(engine: &Engine) -> Vec<Unrouted> {
    let unrouted = |event| match event {
        CallEvent::Unrouted(row) => Some(row),
        _ => None,
    };
    events(engine).into_iter().filter_map(unrouted).collect()
}

async fn connect(engine: &Engine, worker: &str) -> (WorkerConnection, Frames) {
    let seal = testing::arm_check(engine, worker);
    testing::connect(engine, &seal).await
}

async fn register_as(engine: &Engine, worker: &WorkerConnection, id: &str, more: Value) {
    let mut message = json!({"type": "registerfunction", "id": id});
    let fields = message.as_object_mut().unwrap();
    fields.extend(more.as_object().unwrap().clone());
    let message: Message = serde_json::from_value(message).unwrap();
    engine.router_msg(worker, &message).await.unwrap();
}

/// The next call that `rx` gets, answered with `FORBIDDEN` by its worker.
async fn answer_forbidden(engine: &Engine, (worker, rx): &mut (WorkerConnection, Frames)) {
    let (invocation_id, function_id) = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(Message::InvokeFunction {
                invocation_id,
                function_id,
                ..
            }) = rx.recv().await.expect("open").into_message()
            {
                break (invocation_id, function_id);
            }
        }
    })
    .await
    .expect("the worker gets the call");
    let answer = json!({"type": "invocationresult", "invocation_id": invocation_id,
        "function_id": function_id, "error": {"code": FORBIDDEN, "message": "private"}});
    let answer: Message = serde_json::from_value(answer).unwrap();
    engine.router_msg(worker, &answer).await.unwrap();
}

/// The record says which call the engine itself refused, before the caller has the answer. Also
/// with a policy, whose path has a check of its own.
#[tokio::test]
async fn a_call_that_the_engine_refuses_is_unrouted() {
    for policy in [false, true] {
        let engine = engine();
        let (orders, _orders_rx) = connect(&engine, "orders").await;
        register_as(&engine, &orders, "orders::on-run", json!({"private": true})).await;
        if policy {
            let schema = json!({"type": "string", "x-iii-function-ref": true});
            register_as(
                &engine,
                &orders,
                "orders::marked",
                json!({"request_format": schema}),
            )
            .await;
        }
        assert_eq!(
            engine.function_has_policy("default", "orders::marked"),
            policy
        );
        let mut driver = check_client_frames(&engine).await;
        let code = call(&engine, &mut driver, "orders::on-run", json!({}), None).await;
        assert_eq!(code.as_deref(), Some(FORBIDDEN));

        let all = events(&engine);
        let [CallEvent::Call(call), CallEvent::Unrouted(row)] = &all[all.len() - 2..] else {
            panic!("the call, then the refusal: {all:?}");
        };
        assert_eq!(row.invocation_id, call.invocation_id);
        assert_eq!(row.function_id, "orders::on-run");
        assert_eq!(row.namespace, call.namespace);
        assert_eq!(row.worker, call.caller.worker);
        assert_eq!(row.proof, Some(Proof::CheckToken));
    }
}

/// A worker cannot make the event: not with its own `FORBIDDEN`, not with a function that was
/// private when the call came to be known, and a call of its own is not one of the check.
#[tokio::test]
async fn a_worker_that_answers_forbidden_makes_no_unrouted_call() {
    let engine = engine();
    let mut orders = connect(&engine, "orders").await;
    let mut driver = check_client_frames(&engine).await;
    register_as(&engine, &orders.0, "orders::flip", json!({"private": true})).await;
    register_as(
        &engine,
        &orders.0,
        "orders::flip",
        json!({"private": false}),
    )
    .await;
    let (code, ()) = tokio::join!(
        call(&engine, &mut driver, "orders::flip", json!({}), None),
        answer_forbidden(&engine, &mut orders),
    );
    assert_eq!(code.as_deref(), Some(FORBIDDEN));
    assert!(unrouted(&engine).is_empty());

    // A mock answers it too.
    let mocks = json!([{"function_id": "orders::flip",
        "response": {"error": {"code": FORBIDDEN, "message": "private"}}}]);
    engine
        .calls
        .set_mocks(serde_json::from_value(mocks).unwrap());
    let code = call(&engine, &mut driver, "orders::flip", json!({}), None).await;
    assert_eq!(code.as_deref(), Some(FORBIDDEN));
    assert!(unrouted(&engine).is_empty());

    // Its own refused call has its own name and proof.
    let (stock, _stock_rx) = connect(&engine, "stock").await;
    register_as(&engine, &stock, "stock::on-run", json!({"private": true})).await;
    let code = call(&engine, &mut orders, "stock::on-run", json!({}), None).await;
    assert_eq!(code.as_deref(), Some(FORBIDDEN));
    let [row] = &unrouted(&engine)[..] else {
        panic!("one event")
    };
    assert_eq!((&*row.worker, row.proof), ("orders", Some(Proof::RunToken)));
}

/// The call of the check gets its answer, and what an observer of it starts reaches nobody: its
/// target is private now, or gone. It is no refused call of the check, and no delivery.
#[tokio::test]
async fn a_delivery_that_reaches_nobody_is_not_in_the_record() {
    for gone in [false, true] {
        a_delivery_that_reaches_nobody(gone).await;
    }
}

async fn a_delivery_that_reaches_nobody(gone: bool) {
    let engine = engine();
    let mut orders = connect(&engine, "orders").await;
    register(&engine, &orders.0, "orders::create").await;
    register(&engine, &orders.0, "orders::sink").await;
    let observe = json!({"type": "observe", "id": "one",
        "source": {"function_id": "orders::create"},
        "target": {"function_id": "orders::sink"}});
    let observe: Message = serde_json::from_value(observe).unwrap();
    engine.router_msg(&orders.0, &observe).await.unwrap();
    if gone {
        let message = json!({"type": "unregisterfunction", "id": "orders::sink"});
        let message: Message = serde_json::from_value(message).unwrap();
        engine.router_msg(&orders.0, &message).await.unwrap();
    } else {
        register_as(&engine, &orders.0, "orders::sink", json!({"private": true})).await;
    }

    let mut driver = check_client_frames(&engine).await;
    let (code, ()) = tokio::join!(
        call(&engine, &mut driver, "orders::create", json!({}), None),
        answer_forbidden(&engine, &mut orders),
    );
    assert_eq!(code.as_deref(), Some(FORBIDDEN));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let events = events(&engine);
    assert!(unrouted(&engine).is_empty(), "{events:?}");
    let delivered = |event: &CallEvent| matches!(event, CallEvent::Deliver(_));
    assert!(!events.iter().any(delivered), "{events:?}");
}

/// A call through the observer `one`.
fn through(invocation_id: Option<Uuid>, more: Value) -> Value {
    let mut frame = json!({"type": "invokefunction", "invocation_id": invocation_id,
        "function_id": "ignored", "data": {"n": 1}, "caller": {"function_id": "orders::go"},
        "activation": {"observer_id": "one"}});
    let fields = frame.as_object_mut().unwrap();
    fields.extend(more.as_object().unwrap().clone());
    frame
}

/// Each attempt in the record, with what came of it: the number of its calls and its denials.
async fn attempts(engine: &Engine) -> Vec<(Attempt, Vec<Call>, Vec<String>)> {
    tokio::time::sleep(Duration::from_millis(100)).await;
    let events = events(engine);
    let of = |attempt: &Attempt| {
        let calls = events.iter().filter_map(|event| match event {
            CallEvent::Call(call) if call.attempt == Some(attempt.attempt) => Some(call.clone()),
            _ => None,
        });
        let denied = events.iter().filter_map(|event| match event {
            CallEvent::Denied(row) if row.attempt == attempt.attempt => Some(row.code.clone()),
            _ => None,
        });
        (calls.collect(), denied.collect())
    };
    let attempts = events.iter().filter_map(|event| match event {
        CallEvent::Attempt(attempt) => {
            let (calls, denied) = of(attempt);
            Some((attempt.clone(), calls, denied))
        }
        _ => None,
    });
    attempts.collect()
}

/// How many calls the worker got.
fn got(rx: &mut Frames) -> usize {
    let mut got = 0;
    while let Ok(outbound) = rx.try_recv() {
        got += usize::from(matches!(
            outbound.into_message(),
            Some(Message::InvokeFunction { .. })
        ));
    }
    got
}

/// `orders` hosts `orders::create` and says itself when an observer of it is active. `stock` hosts
/// `stock::sink`.
async fn orders_and_stock(
    engine: &Engine,
) -> ((WorkerConnection, Frames), (WorkerConnection, Frames)) {
    let orders = connect(engine, "orders").await;
    let stock = connect(engine, "stock").await;
    let features = ["observe.v1".to_string()];
    assert!(orders.0.features.set(&features));
    register(engine, &orders.0, "orders::create").await;
    register(engine, &stock.0, "stock::sink").await;
    (orders, stock)
}

/// A worker sends a call through an observer before the engine can know that it may, all in one
/// segment. In each order, the record has the attempt, and it has the call when it went out.
#[tokio::test]
async fn a_call_through_an_observer_is_in_the_record_in_each_order_of_the_frames() {
    let observe = json!({"type": "observe", "id": "one",
        "source": {"function_id": "orders::create"},
        "target": {"function_id": "stock::sink"}});
    let ack = json!({"type": "observerack", "id": "one", "function_id": "orders::create",
        "revision": 1_000_000_000});
    let remove = json!({"type": "unobserve", "id": "one"});
    let invoke = through(None, json!({}));
    let frames = [&invoke, &observe, &ack, &remove];
    let mut went_out = 0;
    for order in 0..24 {
        // The permutation number `order`.
        let (mut rest, mut order) = (frames.to_vec(), order);
        let mut sent = Vec::new();
        while !rest.is_empty() {
            sent.push(rest.remove(order % rest.len()));
            order /= rest.len() + 1;
        }
        // With no last `unobserve`: the order that a worker needs.
        if sent.last() == Some(&&remove) {
            sent.pop();
        }
        // The observer is there and not active, or not there.
        for before in [false, true] {
            let engine = engine();
            let ((orders, _orders_rx), (_stock, mut stock_rx)) = orders_and_stock(&engine).await;
            let first = before.then_some(&observe);
            for frame in first.into_iter().chain(sent.iter().copied()) {
                let frame: Message = serde_json::from_value(frame.clone()).unwrap();
                engine.router_msg(&orders, &frame).await.unwrap();
            }
            let rows = attempts(&engine).await;
            let [(attempt, calls, denied)] = &rows[..] else {
                panic!("{sent:?}: {rows:?}")
            };
            assert_eq!(attempt.observer.as_deref(), Some("one"));
            assert_eq!(attempt.caller.worker, "orders");
            assert_eq!(attempt.caller.function_id.as_deref(), Some("orders::go"));
            assert_eq!(calls.len() + denied.len(), 1, "{sent:?}: {rows:?}");
            let out = got(&mut stock_rx);
            assert_eq!(calls.len(), out, "{sent:?}: {rows:?}");
            went_out += out;
            for call in calls {
                assert_eq!(call.function_id, "stock::sink");
                assert_eq!(call.host, Some(Host::Worker("stock".into())));
                let by = call.observing.as_ref().expect("its maker");
                assert_eq!(
                    (by.worker.as_str(), by.proof),
                    ("orders", Some(Proof::RunToken))
                );
            }
        }
    }
    assert!(
        went_out > 0,
        "an order that lets the call out is in the test"
    );
}

/// The number that pairs the two rows is of the engine: a refused call does not explain another
/// one with the same `invocation_id`.
#[tokio::test]
async fn two_calls_with_one_invocation_id_are_two_attempts() {
    let engine = engine();
    let ((orders, _orders_rx), (_stock, mut stock_rx)) = orders_and_stock(&engine).await;
    let id = Some(Uuid::new_v4());
    for frame in [
        through(id, json!({"activation": {"observer_id": "nobody"}})),
        through(id, json!({})),
        json!({"type": "observe", "id": "one", "source": {"function_id": "orders::create"},
            "target": {"function_id": "stock::sink"}}),
        json!({"type": "observerack", "id": "one", "function_id": "orders::create",
            "revision": 1_000_000_000}),
    ] {
        let frame: Message = serde_json::from_value(frame).unwrap();
        engine.router_msg(&orders, &frame).await.unwrap();
    }
    let rows = attempts(&engine).await;
    let [(_, none, denied), (_, calls, not_denied)] = &rows[..] else {
        panic!("{rows:?}")
    };
    assert!(none.is_empty() && not_denied.is_empty(), "{rows:?}");
    assert_eq!(denied[..], ["OBSERVER_NOT_FOUND"]);
    assert_eq!((calls.len(), got(&mut stock_rx)), (1, 1), "{rows:?}");
}

/// The engine refuses a call of a worker that does not host the observed function, one of a target
/// that is private by now, and one with an FX context that it does not know. None is a call of the
/// worker that made the observer.
#[tokio::test]
async fn a_refused_call_through_an_observer_is_denied() {
    let engine = engine();
    let ((orders, _orders_rx), (stock, mut stock_rx)) = orders_and_stock(&engine).await;
    for frame in [
        json!({"type": "observe", "id": "one", "source": {"function_id": "orders::create"},
            "target": {"function_id": "stock::sink"}}),
        json!({"type": "observerack", "id": "one", "function_id": "orders::create",
            "revision": 1_000_000_000}),
    ] {
        let frame: Message = serde_json::from_value(frame).unwrap();
        engine.router_msg(&orders, &frame).await.unwrap();
    }
    let send = async |worker: &WorkerConnection, more: Value| {
        let frame: Message = serde_json::from_value(through(None, more)).unwrap();
        engine.router_msg(worker, &frame).await.unwrap();
        attempts(&engine).await.pop().expect("an attempt")
    };
    let (by, calls, denied) = send(&stock, json!({})).await;
    assert_eq!((by.caller.worker.as_str(), calls.len()), ("stock", 0));
    assert_eq!(denied, ["NOT_FUNCTION_OWNER"]);

    let context = json!({"fx_context": Uuid::new_v4()});
    let (_, calls, denied) = send(&orders, context.clone()).await;
    assert_eq!((calls.len(), denied.len()), (0, 1));
    // Also a direct call: the engine refuses it before it looks for the function.
    let mut direct = through(None, context);
    direct.as_object_mut().unwrap().remove("activation");
    let direct: Message = serde_json::from_value(direct).unwrap();
    engine.router_msg(&orders, &direct).await.unwrap();
    let last = events(&engine).pop();
    assert!(matches!(&last, Some(CallEvent::Call(call)) if call.function_id == "ignored"));
    // The record never has the payload of this one.
    let closed = json!({"type": "invokefunction", "function_id": SEAL_CONTROL_FUNCTIONS[0],
        "data": {"id": "x"}, "fx_context": Uuid::new_v4()});
    let closed: Message = serde_json::from_value(closed).unwrap();
    engine.router_msg(&orders, &closed).await.unwrap();
    let last = refusals(&engine).pop().expect("a refusal");
    assert_eq!(last.function_id.as_deref(), Some(SEAL_CONTROL_FUNCTIONS[0]));

    register_as(&engine, &stock, "stock::sink", json!({"private": true})).await;
    let (_, calls, denied) = send(&orders, json!({})).await;
    assert_eq!((calls.len(), denied.len()), (0, 1));
    assert_eq!(got(&mut stock_rx), 0);
}

/// Two long ids that start the same are two refusals, also past the limit of the record.
#[tokio::test]
async fn a_long_id_is_whole_in_the_record_of_a_refusal() {
    let engine = engine();
    let mut orders = connect(&engine, "orders").await;
    let id = |length: usize, last: &str| format!("compose::{}{last}", "a".repeat(length));
    let (short, long) = (id(300, ""), id(9000, ""));
    let ids = [&short, "x"].concat();
    for id in [
        &ids,
        &[&short, "y"].concat(),
        &[&long, "x"].concat(),
        &[&long, "y"].concat(),
    ] {
        call(&engine, &mut orders, id, json!({"id": id}), Some(id)).await;
    }
    let refused = refusals(&engine);
    let kept: Vec<&str> = refused
        .iter()
        .map(|row| row.function_id.as_deref().unwrap())
        .collect();
    assert_eq!(kept[..2], [[&short, "x"].concat(), [&short, "y"].concat()]);
    assert_ne!(kept[2], kept[3]);
    for row in &refused[2..] {
        let id = row.function_id.as_deref().unwrap();
        assert!(id.len() < 400 && id.contains("9010 bytes"), "{id}");
        assert_eq!(row.id.as_deref(), Some(id));
        assert_eq!(row.caller_function_id.as_deref(), Some(id));
    }
}

const PROVIDER: &str = "engine::queue::enqueue";

fn enqueue(invocation_id: Option<Uuid>, function_id: &str) -> Message {
    let frame = json!({"type": "invokefunction", "invocation_id": invocation_id,
        "function_id": function_id, "data": {"n": 1}, "caller": {"function_id": "orders::go"},
        "action": {"type": "enqueue", "queue": "default"}});
    serde_json::from_value(frame).unwrap()
}

/// The rows of the calls that the engine made itself.
fn made(engine: &Engine) -> Vec<Made> {
    let events = events(engine).into_iter();
    let made = events.filter_map(|event| match event {
        CallEvent::Made(row) => Some(row),
        _ => None,
    });
    made.collect()
}

/// The engine calls the queue provider for the worker that enqueues. The record has the attempt
/// when the engine has read the message, whoever has the function that the worker names, also
/// when nobody waits for an answer and with no provider.
#[tokio::test]
async fn an_enqueue_is_a_call_of_the_queue_provider_by_the_worker() {
    for named in ["orders::create", "stock::sink", "nobody::has"] {
        for waits in [true, false] {
            for provider in [true, false] {
                let engine = engine();
                let ((orders, _orders_rx), (stock, mut stock_rx)) = orders_and_stock(&engine).await;
                if provider {
                    register(&engine, &stock, PROVIDER).await;
                }
                got(&mut stock_rx);
                let frame = enqueue(waits.then(Uuid::new_v4), named);
                engine.router_msg(&orders, &frame).await.unwrap();

                // The engine did not run a task since the message.
                let events = events(&engine);
                let Some(CallEvent::Attempt(attempt)) = events.last() else {
                    panic!("{named}: {events:?}")
                };
                assert_eq!(
                    (attempt.why, &attempt.observer),
                    (Some(Why::Enqueue), &None)
                );
                assert!(made(&engine).is_empty());

                tokio::time::sleep(Duration::from_millis(50)).await;
                let rows = made(&engine);
                let [row] = &rows[..] else {
                    panic!("{named}: {rows:?}")
                };
                assert_eq!(
                    (row.function_id.as_str(), row.why),
                    (PROVIDER, Why::Enqueue)
                );
                assert_eq!(row.attempt, Some(attempt.attempt));
                assert_eq!(row.host, provider.then(|| Host::Worker("stock".into())));
                assert_eq!(row.caller.as_ref(), Some(&attempt.caller));
                assert_eq!(attempt.caller.worker, "orders");
                assert_eq!(attempt.caller.proof, Some(Proof::RunToken));
                assert_eq!(attempt.caller.function_id.as_deref(), Some("orders::go"));
                assert_eq!(got(&mut stock_rx), usize::from(provider));
            }
        }
    }
}

/// A mock answers a direct call: the engine makes no call. An enqueue goes on, as the queue makes
/// the call of the function later.
#[tokio::test]
async fn a_mocked_call_makes_no_call_of_the_engine() {
    let engine = engine();
    let (mut orders, (stock, mut stock_rx)) = orders_and_stock(&engine).await;
    register(&engine, &stock, PROVIDER).await;
    got(&mut stock_rx);
    let mocks =
        [PROVIDER, "stock::sink"].map(|id| json!({"function_id": id, "response": {"result": 1}}));
    engine
        .calls
        .set_mocks(serde_json::from_value(json!(mocks)).unwrap());
    let code = call(&engine, &mut orders, PROVIDER, json!({}), None).await;
    assert_eq!((code, got(&mut stock_rx)), (None, 0));
    assert!(made(&engine).is_empty());

    let frame = enqueue(None, "stock::sink");
    engine.router_msg(&orders.0, &frame).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!((made(&engine).len(), got(&mut stock_rx)), (1, 1));
}

/// The one place of the calls of the engine writes the row of each cause, also when the engine
/// refuses the call there. A function that the engine hosts is no worker's.
#[tokio::test]
async fn a_call_of_the_engine_is_recorded_with_its_cause() {
    let engine = engine();
    let ((orders, _orders_rx), (stock, mut stock_rx)) = orders_and_stock(&engine).await;
    register_as(&engine, &stock, "stock::own", json!({"private": true})).await;
    host(&engine, "engine::hosted");
    got(&mut stock_rx);
    let stock_has = Some(Host::Worker("stock".into()));
    for (id, host, out) in [
        ("stock::sink", stock_has.clone(), 1),
        ("stock::own", stock_has, 0),
        ("nobody::has", None, 0),
    ] {
        let before = made(&engine).len();
        let call = engine.call(Cause::unknown(), id, json!({}));
        let _ = tokio::time::timeout(Duration::from_millis(50), call).await;
        let rows = made(&engine);
        let [row] = &rows[before..] else {
            panic!("{id}: {rows:?}")
        };
        assert_eq!((row.function_id.as_str(), &row.host), (id, &host));
        assert_eq!(
            (row.why, &row.caller, row.attempt),
            (Why::Unknown, &None, None)
        );
        assert_eq!(got(&mut stock_rx), out);
    }
    let before = made(&engine).len();
    let call = engine.call(Cause::unknown(), "engine::hosted", json!({}));
    let _ = tokio::time::timeout(Duration::from_millis(50), call).await;
    assert_eq!(made(&engine).len(), before);

    // An engine function that runs for a call of `orders`.
    let ctx = crate::observer::InvocationCtx::from_connection(
        orders.id,
        engine.worker_registry.clone(),
        serde_json::from_value(json!({"function_id": "orders::go"})).unwrap(),
        None,
    );
    let cause = crate::observer::InvocationCtx::scope(Arc::new(ctx), async {
        engine.cause_of_invocation(Why::Sandbox)
    })
    .await;
    let caller = cause.caller.expect("the worker");
    assert_eq!(
        (caller.worker.as_str(), caller.function_id.as_deref()),
        ("orders", Some("orders::go"))
    );
    assert!(engine.cause_of_invocation(Why::Sandbox).caller.is_none());
}
