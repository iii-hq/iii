// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;
use crate::{
    engine::EngineTrait,
    observer::events::{ON_FX_CHANGED, test_support},
    protocol::ErrorBody,
    workers::{engine_fn::EngineFunctionsWorker, traits::Worker},
};

async fn engine() -> Arc<Engine> {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    let functions = EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap();
    functions.register_functions(engine.clone());
    functions.initialize().await.unwrap();
    engine
}

fn entry(kinds: &[&str]) -> Option<Value> {
    let item = |kind| json!({"kind": kind, "name": "store:Entry"});
    effects(kinds.iter().map(item).collect())
}

fn texts(touches: &Value) -> Vec<&str> {
    let touches = touches.as_array().unwrap();
    touches
        .iter()
        .map(|touch| touch["text"].as_str().unwrap())
        .collect()
}

async fn audit(engine: &Engine, input: Value) -> Result<Value, ErrorBody> {
    let cause = crate::engine::Cause::unknown();
    let answer = engine.call(cause, "engine::fx::audit", input).await;
    answer.map(Option::unwrap)
}

/// Sends a call in a turn of an agent.
async fn in_turn(engine: &Engine, worker: &WorkerConnection, turn: &str, message: Message) {
    let mut message = message;
    if let Message::InvokeFunction { baggage, .. } = &mut message {
        *baggage = Some(format!("iii.session.id=s-1,iii.message.id={turn}"));
    }
    engine.router_msg(worker, &message).await.unwrap();
}

/// The audit, once it has `rows` rows: a call runs beside the one who sends it.
async fn audit_of(engine: &Engine, input: Value, rows: usize) -> Value {
    for _ in 0..200 {
        let answer = audit(engine, input.clone()).await.unwrap();
        if answer["matched"] == rows {
            return answer;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("{input}: {}", audit(engine, input.clone()).await.unwrap());
}

#[tokio::test]
async fn a_turn_can_be_asked_what_it_could_touch_and_what_was_refused() {
    let engine = engine().await;
    let (store, mut store_rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    enable_fx_delivery(&store);
    for (name, kind) in [
        ("store::get", "read"),
        ("store::set", "write"),
        ("store::drop", "delete"),
    ] {
        register_fx(&engine, &store, &mut store_rx, name, entry(&[kind])).await;
    }
    let (agent, mut agent_rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    for turn in ["t-1", "t-1", "t-2"] {
        in_turn(&engine, &agent, turn, call("store::get", None, None)).await;
    }
    in_turn(&engine, &agent, "t-1", call("store::set", None, None)).await;
    let reads = json!([{"name": "reads", "grade": "declared", "effects": {"read": "all"}}]);
    let mut limited = call("engine::fx::call", None, None);
    if let Message::InvokeFunction { data, .. } = &mut limited {
        *data = json!({"function_id": "store::drop", "allowed_effects": reads, "payload": {}});
    }
    in_turn(&engine, &agent, "t-1", limited).await;
    let refused = next_protocol_frame(&mut agent_rx).await;
    assert!(matches!(
        refused,
        Message::InvocationResult { error: Some(error), .. } if error.code == "FX_DENIED"
    ));

    let turn = json!({"session_id": "s-1", "turn_id": "t-1"});
    let whole = audit_of(&engine, turn, 3).await;
    // What was refused did not run, so the turn could not touch it.
    assert_eq!(
        texts(&whole["touches"]),
        ["changes Entry of store", "reads Entry of store"]
    );
    let calls = whole["calls"].as_array().unwrap();
    let of = |name: &str| {
        calls
            .iter()
            .find(|call| call["function_id"] == name)
            .unwrap()
    };
    assert_eq!(of("store::get")["calls"], 2);
    assert_eq!(of("store::get")["grade"], "confirmed");
    assert_eq!(of("store::drop")["refused"], "FX_DENIED");
    assert_eq!(whole["dropped"], 0);

    let writes = json!({"kind": "write", "name": "store:Entry"});
    let writes = audit_of(&engine, writes, 1).await;
    assert_eq!(writes["calls"][0]["turn_id"], "t-1");
    audit_of(&engine, json!({"refused": true}), 1).await;

    // The audit tells what a call could touch then, not what the function can touch now.
    while store_rx.try_recv().is_ok() {}
    let wider = entry(&["read", "delete"]);
    register_fx(&engine, &store, &mut store_rx, "store::get", wider).await;
    in_turn(&engine, &agent, "t-2", call("store::get", None, None)).await;
    let turn = audit_of(&engine, json!({"turn_id": "t-2"}), 2).await;
    let deletes = json!({"turn_id": "t-2", "kind": "delete"});
    audit_of(&engine, deletes, 1).await;
    assert_eq!(turn["calls"].as_array().unwrap().len(), 2);

    let wrong = audit(&engine, json!({"kind": "writes"})).await.unwrap_err();
    assert_eq!(wrong.code, "INVALID_ARGUMENTS");
}

#[tokio::test]
async fn an_observer_is_told_when_a_function_can_touch_more_also_after_a_restart() {
    let engine = engine().await;
    let mut events = test_support::capture(&engine, "test::changed");
    let _socket =
        test_support::observe_input(&engine, "obs", ON_FX_CHANGED, "test::changed", None).await;
    let (store, mut rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    enable_fx_delivery(&store);
    register_fx(&engine, &store, &mut rx, "store::get", entry(&["read"])).await;
    let uses = effects(json!([{"kind": "call", "function": "store::get"}]));
    register_fx(&engine, &store, &mut rx, "desk::take", uses).await;
    // A new function is no change, and neither is the same registration again.
    let quiet = std::time::Duration::from_millis(250);
    tokio::time::sleep(quiet).await;
    register_fx(&engine, &store, &mut rx, "store::get", entry(&["read"])).await;
    tokio::time::sleep(quiet).await;
    assert!(events.try_recv().is_err());

    let wider = entry(&["read", "delete"]);
    register_fx(&engine, &store, &mut rx, "store::get", wider).await;
    let event = test_support::next(&mut events).await;
    assert_eq!(event["event"], "fx_changed");
    let changed = event["functions"].as_array().unwrap();
    // Also the one that only calls it.
    let ids: Vec<&Value> = changed.iter().map(|one| &one["function_id"]).collect();
    assert_eq!(ids, ["desk::take", "store::get"]);
    for one in changed {
        assert_eq!(texts(&one["more"]), ["deletes Entry of store"]);
        assert_eq!(one["less"], json!([]));
    }

    engine.cleanup_worker(&store).await;
    tokio::time::sleep(quiet).await;
    let (store, mut rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    enable_fx_delivery(&store);
    register_fx(&engine, &store, &mut rx, "store::get", None).await;
    let event = test_support::next(&mut events).await;
    let back = &event["functions"][0];
    assert_eq!(back["function_id"], "store::get");
    assert_eq!(back["grade_before"], "confirmed");
    assert_eq!(back["grade"], "unknown");
    assert_eq!(
        texts(&back["more"]),
        ["calls store::get, and nobody says what that does"]
    );
}
