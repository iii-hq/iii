//! `worker_name_conflict: wait` with `idle_timeout_ms`: a replacement started
//! while the current owner of its worker name is still connected takes the
//! name, and the registrations it queued, once that owner's session ends.

mod observe_support;

use futures_util::SinkExt;
use observe_support::{Client, Setup, TestEngine, connect, eventually, registered, spawn};
use serde_json::json;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as WsMessage;

async fn engine() -> TestEngine {
    spawn(Setup {
        worker_manager: Some(json!({ "worker_name_conflict": "wait", "idle_timeout_ms": 1000 })),
        ..Setup::default()
    })
    .await
}

fn name_of(t: &TestEngine, worker: &Client) -> Option<String> {
    t.engine.worker_registry.get_worker_name(&worker.worker_id)
}

fn rejected(frame: &serde_json::Value) -> bool {
    frame["type"] == "registrationrejected"
}

/// The owner freezes (registers, then never reads or writes again). Its
/// session is dropped at the deadline: the call in flight to it fails, and
/// the waiting replacement takes the name and its queued function.
#[tokio::test]
async fn a_frozen_owner_is_dropped_and_the_waiter_takes_its_name_and_functions() {
    let t = engine().await;
    let mut caller = connect(&t, "caller", true).await;

    let (mut frozen, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}/", t.port))
        .await
        .unwrap();
    for frame in [
        json!({ "type": "invokefunction", "function_id": "engine::workers::register",
                "data": { "runtime": "test", "version": "0.27.0", "name": "svc" },
                "action": { "type": "void" } }),
        json!({ "type": "registerfunction", "id": "svc::run" }),
    ] {
        frozen
            .send(WsMessage::Text(frame.to_string().into()))
            .await
            .unwrap();
    }
    registered(&t.engine, "default", "svc::run").await;
    let in_flight = caller.call("svc::run", json!({ "n": 1 })).await;

    let mut waiter = Client::connect_with(t.port, "svc", true, None).await;
    waiter.register_function("svc::run").await;

    let failed = caller.result(in_flight).await;
    assert!(
        !failed["error"].is_null(),
        "the call in flight to the dropped owner fails: {failed}"
    );
    assert!(
        eventually(|| name_of(&t, &waiter).as_deref() == Some("svc")).await,
        "the waiter takes the name"
    );
    assert!(!waiter.has_seen(rejected));

    let call = caller.call("svc::run", json!({ "n": 2 })).await;
    let invoke = waiter.invoked("svc::run").await;
    waiter.reply(&invoke, json!({ "by": "waiter" })).await;
    assert_eq!(caller.result(call).await["result"]["by"], "waiter");
    drop(frozen);
}

/// The owner reconnects (a network blip) while a replacement waits: its
/// `Reattach` keeps the name for it, and the replacement keeps waiting.
#[tokio::test]
async fn a_reattaching_owner_keeps_its_name_from_a_waiter() {
    let t = engine().await;
    let owner = connect(&t, "svc", true).await;
    let mut waiter = Client::connect_with(t.port, "svc", true, None).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiter.has_seen(rejected), "the replacement waits");

    let identity = (owner.worker_id, owner.reattach_token.clone());
    let mut back = Client::connect_with(t.port, "svc", true, Some(identity)).await;
    assert!(
        eventually(|| name_of(&t, &back).as_deref() == Some("svc")).await,
        "the returning owner keeps its name"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!back.has_seen(rejected));
    assert!(!waiter.has_seen(rejected));
    assert_eq!(name_of(&t, &waiter), None, "the replacement still waits");
    drop(owner);
}

/// A replacement that disconnects while waiting stops waiting: it never takes
/// the name, and the next worker does once the owner leaves.
#[tokio::test]
async fn a_waiter_that_disconnects_stops_waiting() {
    let t = engine().await;
    let owner = connect(&t, "svc", true).await;
    let waiter = Client::connect_with(t.port, "svc", true, None).await;
    let waiter_id = waiter.worker_id;
    tokio::time::sleep(Duration::from_millis(200)).await;
    waiter.disconnect().await;
    assert!(eventually(|| t.engine.worker_registry.get_worker(&waiter_id).is_none()).await);

    owner.disconnect().await;
    let _next = connect(&t, "svc", true).await;
    assert_eq!(t.engine.worker_registry.get_worker_name(&waiter_id), None);
}
