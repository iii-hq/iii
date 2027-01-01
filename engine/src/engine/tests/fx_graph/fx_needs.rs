// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;
use crate::{
    engine::EngineTrait,
    fx::WorkerFx,
    protocol::ErrorBody,
    workers::{engine_fn::EngineFunctionsWorker, traits::Worker},
};

async fn engine() -> Arc<Engine> {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .unwrap()
        .register_functions(engine.clone());
    engine
}

async fn needs(engine: &Engine, input: Value) -> Result<Value, ErrorBody> {
    engine
        .call(crate::engine::Cause::unknown(), "engine::fx::needs", input)
        .await
        .map(Option::unwrap)
}

/// A store, and what a worker that is not there yet says about itself.
async fn store(engine: &Engine) -> (WorkerConnection, mpsc::Receiver<Outbound>) {
    let (worker, mut rx) = connect(engine, DEFAULT_NAMESPACE).await;
    enable_fx_delivery(&worker);
    for (name, list) in [
        (
            "store::get",
            json!([{"kind": "read", "name": "store:Entry"}]),
        ),
        (
            "store::set",
            json!([{"kind": "write", "name": "store:Entry"}]),
        ),
        (
            "store::drop",
            json!([{"kind": "delete", "name": "store:Entry"}]),
        ),
    ] {
        register_fx(engine, &worker, &mut rx, name, effects(list)).await;
    }
    (worker, rx)
}

fn desk(calls: &[&str]) -> Value {
    let list: Vec<Value> = calls
        .iter()
        .map(|call| json!({"kind": "call", "function": call}))
        .collect();
    json!([{"id": "desk::take", "effects": list, "grade": "confirmed",
        "earned_by": {"tool": "test", "method": "compiled", "gaps": []}}])
}

fn texts(answer: &Value) -> Vec<&str> {
    let touches = answer["touches"].as_array().unwrap();
    touches
        .iter()
        .map(|t| t["text"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_new_worker_needs_what_its_calls_touch_and_nothing_more() {
    let engine = engine().await;
    let _store = store(&engine).await;
    let answer = needs(
        &engine,
        json!({"worker": "desk", "functions": desk(&["store::get", "store::set"])}),
    )
    .await
    .unwrap();
    assert_eq!(
        texts(&answer),
        [
            "changes Entry of store, through store::set",
            "reads Entry of store, through store::get"
        ]
    );
    assert_eq!(answer["refused"], json!([]));
    assert_eq!(answer["missing"], json!([]));
    assert!(answer.get("now").is_none());

    // The sets are in the shape a worker registers with, and they let exactly these calls pass.
    let (worker, mut rx) = connect(&engine, DEFAULT_NAMESPACE).await;
    let fx = WorkerFx::parse(&json!({"allowed_effects": answer["allowed_effects"]})).unwrap();
    let scope = fx.scope(Some("desk"), &worker.id.to_string()).unwrap();
    engine.set_worker_fx(&worker.id, fx, scope);
    for (target, passes) in [
        ("store::get", true),
        ("store::set", true),
        ("store::drop", false),
    ] {
        engine
            .router_msg(&worker, &call(target, None, None))
            .await
            .unwrap();
        let answer = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            next_protocol_frame(&mut rx),
        )
        .await;
        let refused = match answer {
            Ok(Message::InvocationResult {
                error: Some(error), ..
            }) => {
                assert_eq!(error.code, "FX_DENIED");
                true
            }
            _ => false,
        };
        assert_eq!(!refused, passes, "{target}");
    }

    // Asking did not put the new worker into the mesh.
    assert!(view(&engine, DEFAULT_NAMESPACE, "desk::take").is_none());
}

#[tokio::test]
async fn a_running_worker_shows_what_an_edit_would_add() {
    let engine = engine().await;
    let _store = store(&engine).await;
    let (tx, _rx) = mpsc::channel(32);
    let mut worker = WorkerConnection::new(tx);
    worker.name = Some("desk".into());
    engine.worker_registry.register_worker(worker.clone());
    engine.begin_namespace_resolution(&worker);
    engine
        .resolve_connection_namespace(&worker, DEFAULT_NAMESPACE)
        .await;
    let first = json!({"worker": "desk", "functions": desk(&["store::set"])});
    let sets = needs(&engine, first.clone()).await.unwrap()["allowed_effects"].clone();
    let fx = WorkerFx::parse(&json!({"allowed_effects": sets})).unwrap();
    let scope = fx.scope(Some("desk"), &worker.id.to_string()).unwrap();
    engine.set_worker_fx(&worker.id, fx, scope);

    let same = needs(&engine, first).await.unwrap();
    assert_eq!(same["now"], json!({"allowed_effects": sets, "beyond": []}));

    let more = json!({"worker": "desk", "functions": desk(&["store::set", "store::drop"])});
    let more = needs(&engine, more).await.unwrap();
    assert_eq!(more["now"]["allowed_effects"], sets);
    assert_eq!(more["now"]["beyond"][0]["function_id"], "store::drop");
    assert_ne!(more["allowed_effects"], sets);
}

#[tokio::test]
async fn a_function_that_nobody_serves_is_missing_and_unknown() {
    let engine = engine().await;
    let answer = needs(
        &engine,
        json!({"worker": "desk", "functions": desk(&["gone::away"]), "observes": ["gone::event"]}),
    )
    .await
    .unwrap();
    assert_eq!(answer["missing"], json!(["gone::away", "gone::event"]));
    assert_eq!(
        texts(&answer),
        [
            "sees each call of gone::event",
            "calls gone::away, and nobody says what that does"
        ]
    );
    for bad in [
        json!({"worker": "desk"}),
        json!({"worker": "no name", "functions": []}),
    ] {
        assert_eq!(
            needs(&engine, bad).await.unwrap_err().code,
            "INVALID_ARGUMENTS"
        );
    }
}

#[tokio::test]
async fn a_check_says_what_a_call_touches_and_whether_given_sets_allow_it() {
    let engine = engine().await;
    let _store = store(&engine).await;
    let check = |input| engine.call(crate::engine::Cause::unknown(), "engine::fx::check", input);
    let calls = json!([
        {"function_id": "store::get"},
        {"function_id": "store::set"},
        {"function_id": "engine::fx::seal::arm"},
        {"function_id": "gone::away"}
    ]);
    let reads = json!([{"name": "reads", "grade": "declared", "effects": {"read": "all"}}]);
    let answer = check(json!({"calls": calls, "allowed_effects": reads, "touches": true}))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer["scopes"][0]["allowed_effects"], reads);
    let decisions = answer["decisions"].as_array().unwrap();
    let allowed: Vec<bool> = decisions
        .iter()
        .map(|d| d["allowed"].as_bool().unwrap())
        .collect();
    assert_eq!(allowed, [true, false, false, false]);
    assert_eq!(decisions[0]["touches"][0]["text"], "reads Entry of store");
    assert_eq!(decisions[1]["touches"][0]["text"], "changes Entry of store");
    assert_eq!(
        decisions[2]["touches"][0]["text"],
        "calls engine::fx::seal::arm, and nobody says what that does"
    );
    assert!(decisions[3].get("touches").is_none());

    // Without sets the engine's own functions are allowed as ever.
    let plain = check(json!({"calls": [{"function_id": "engine::fx::seal::arm"}]}))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plain["decisions"][0]["allowed"], true);
    assert!(plain["decisions"][0].get("touches").is_none());
    let empty = check(json!({"allowed_effects": []})).await.unwrap_err();
    assert_eq!(empty.code, "INVALID_ARGUMENTS");
}

#[tokio::test]
async fn who_approves_a_worker_sees_where_it_connects_and_how_it_speaks_there() {
    let engine = engine().await;
    let api = |place: Value| json!({"kind": "write", "name": "desk:Api", "place": place});
    let functions = json!([{"id": "desk::send", "grade": "confirmed",
    "earned_by": {"tool": "test", "method": "compiled", "gaps": []},
    "effects": [
        api(json!({"protocol": "tls", "host": "a.example.com", "port": 443})),
        api(json!({"protocol": "tls", "host": "b.example.com", "port": 443})),
        {"kind": "write", "name": "desk:Cache", "place":
            {"protocol": "tcp", "config": "cache.url", "default": "localhost:6379"}},
        {"kind": "write", "name": "desk:Door", "place":
            {"protocol": "tcp", "listen": "127.0.0.1:8080"}},
    ]}]);
    let answer = needs(&engine, json!({"worker": "desk", "functions": functions})).await;
    let answer = answer.unwrap();
    let own = answer["own"].as_array().unwrap();
    let own = own.iter().filter(|touch| touch["kind"] == "connect");
    let own: Vec<&str> = own.map(|touch| touch["text"].as_str().unwrap()).collect();
    assert_eq!(
        own,
        [
            "connects to Api of desk (tls, a.example.com:443; tls, b.example.com:443)",
            "connects to Cache of desk (tcp, the setting cache.url, else localhost:6379)",
        ]
    );
}
