// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The engine of an `fx::check` over real listeners: who may connect, and what a worker of the
//! check reaches of all that the engine hosts.

mod common;

use std::collections::BTreeSet;

use common::fx_seal::{CHECK_TOKEN, SealedEngine, call, digest, guest};
use iii_sandbox_contract::{
    CHECK_ENGINE_FUNCTIONS, CHECK_OWN_CONFIGURATION_CALLS, ControlSecret, SEALED_ENGINE_FUNCTIONS,
    SEALED_OWN_CONFIGURATION_CALLS, SEALED_OWN_FUNCTION_CALLS, TokenHash,
};
use iii_sdk::{IIIClient, RegisterFunction};
use serde_json::{Value, json};

/// The check arms `worker`, whose token is `token`.
async fn arm(control: &IIIClient, worker: &str, token: &str) {
    let request = json!({
        "control_token": ControlSecret::from_bytes(common::fx_seal::SECRET).as_str(),
        "namespace": "default",
        "worker": worker,
        "seal_id": uuid::Uuid::new_v4().simple().to_string(),
        "generation": digest('3'),
        "package": digest('1'),
        "token_hash": TokenHash::of(token),
        "config_name": worker,
        "check": true,
    });
    let armed = call(control, "engine::fx::seal::arm", request).await;
    assert_eq!(armed.expect("arm")["state"], "armed");
}

async fn status(base: &str, path: &str, token: Option<&str>) -> u16 {
    status_from(base, path, token, None).await
}

/// [`status`] of an upgrade with `origin` as its `Origin`, as a browser sends one.
async fn status_from(base: &str, path: &str, token: Option<&str>, origin: Option<&str>) -> u16 {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("{base}{path}").into_client_request().unwrap();
    if let Some(origin) = origin {
        request
            .headers_mut()
            .insert("Origin", origin.parse().unwrap());
    }
    if let Some(token) = token {
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok(_) => 101,
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => response.status().as_u16(),
        Err(other) => panic!("unexpected upgrade error: {other}"),
    }
}

fn code(answer: Result<Value, iii_sdk::Error>) -> Option<String> {
    match answer {
        Err(iii_sdk::Error::Remote { code, .. }) => Some(code),
        _ => None,
    }
}

/// Each route of each listener asks for its own token. The token of a worker does not open the
/// listener of the check, and the token of the check binds no worker.
#[tokio::test]
async fn each_listener_of_a_check_asks_for_its_own_token() {
    let engine = SealedEngine::start_check().await;
    let control = guest(&engine.main, "iii-fx-check", "default", CHECK_TOKEN);
    arm(&control, "orders", "token-of-orders").await;
    let sealed = engine.sealed_url();
    for path in ["/", "/otel", "/ws/channels/some-channel"] {
        for token in [None, Some("guess"), Some("token-of-orders")] {
            assert_eq!(status(&engine.main, path, token).await, 401, "main {path}");
        }
        for token in [None, Some("guess"), Some(CHECK_TOKEN)] {
            assert_eq!(status(&sealed, path, token).await, 401, "sealed {path}");
        }
    }
    assert_eq!(status(&engine.main, "/", Some(CHECK_TOKEN)).await, 101);
    assert_eq!(status(&sealed, "/", Some("token-of-orders")).await, 101);

    // The record names a few of them, so the check can say it.
    let events = call(&control, "engine::calls::events", json!({"after": 0})).await;
    let events = events.unwrap()["events"].as_array().unwrap().clone();
    let refused = events.iter().filter(|event| event["action"] == "connect");
    assert_eq!(refused.count(), 8);
    control.shutdown_async().await;
}

/// No listener of a check admits a browser, not even with the right token. And an `Origin`
/// hides no connection without a token from the record.
#[tokio::test]
async fn no_listener_of_a_check_admits_an_origin_and_the_record_still_has_the_refusal() {
    let engine = SealedEngine::start_check().await;
    let control = guest(&engine.main, "iii-fx-check", "default", CHECK_TOKEN);
    arm(&control, "orders", "token-of-orders").await;
    let sealed = engine.sealed_url();
    for (base, token) in [(&engine.main, CHECK_TOKEN), (&sealed, "token-of-orders")] {
        for path in ["/", "/otel", "/ws/channels/some-channel"] {
            for origin in ["https://example.com", "http://127.0.0.1:8000", "null"] {
                let status = status_from(base, path, Some(token), Some(origin)).await;
                assert_eq!(status, 403, "{base}{path} from {origin}");
            }
        }
        assert_eq!(status(base, "/", Some(token)).await, 101, "{base}");
    }

    let refused = async || {
        let events = call(&control, "engine::calls::events", json!({"after": 0})).await;
        let events = events.unwrap()["events"].as_array().unwrap().clone();
        let refused = events.iter().filter(|event| event["action"] == "connect");
        refused.count()
    };
    assert_eq!(refused().await, 0);
    for (count, base) in [&engine.main, &sealed].into_iter().enumerate() {
        let status = status_from(base, "/", None, Some("https://example.com")).await;
        assert_eq!(status, 401, "{base}");
        assert_eq!(refused().await, count + 1, "{base}");
    }
    control.shutdown_async().await;
}

/// All that the engine hosts, called by a worker of the check: only what a list names answers.
/// A new function of the engine is closed until a list names it.
#[tokio::test]
async fn a_worker_reaches_no_hosted_function_that_no_list_names() {
    let engine = SealedEngine::start_check().await;
    let control = guest(&engine.main, "iii-fx-check", "default", CHECK_TOKEN);
    arm(&control, "orders", "token-of-orders").await;
    let orders = guest(&engine.sealed_url(), "orders", "default", "token-of-orders");
    orders.register_function(
        "orders::total",
        RegisterFunction::new_async(|_: Value| async move { Ok(json!(42)) }),
    );
    engine.owner_of("default", "orders::total").await;

    let hosted: BTreeSet<String> = engine
        .engine()
        .functions
        .iter()
        .map(|function| function._function_id.clone())
        .filter(|id| id != "orders::total")
        .collect();
    for id in ["sandbox::exec", "engine::calls::set", "configuration::list"] {
        assert!(hosted.contains(id), "{id} of {hosted:?}");
    }
    // Each entry of a configuration call here is of another worker.
    let mut open = BTreeSet::new();
    for id in &hosted {
        let answer = call(
            &orders,
            id,
            json!({"id": "stock", "function_id": "stock::x"}),
        )
        .await;
        if code(answer).as_deref() != Some("FORBIDDEN") {
            open.insert(id.as_str());
        }
    }
    let named: BTreeSet<&str> = SEALED_ENGINE_FUNCTIONS
        .iter()
        .chain(&CHECK_ENGINE_FUNCTIONS)
        .copied()
        .filter(|id| hosted.contains(*id))
        .collect();
    assert_eq!(open, named);

    // A call with limits opens nothing that the call itself does not reach.
    let all = json!([{"name": "all", "grade": "self-declared", "effects": {
        "read": "all", "write": "all", "delete": "all", "io": true, "connects": "all"
    }, "unknown": "all"}]);
    for id in hosted.iter().filter(|id| !named.contains(id.as_str())) {
        let within = json!({"function_id": id, "payload": {}, "allowed_effects": all});
        let answer = call(&orders, "engine::fx::call", within).await;
        assert_eq!(code(answer).as_deref(), Some("FORBIDDEN"), "{id}");
    }

    // Its own entry and its own function.
    for id in SEALED_OWN_CONFIGURATION_CALLS
        .iter()
        .chain(&CHECK_OWN_CONFIGURATION_CALLS)
    {
        let answer = call(&orders, id, json!({"id": "orders", "value": {}})).await;
        assert_ne!(code(answer).as_deref(), Some("FORBIDDEN"), "{id}");
    }
    for id in SEALED_OWN_FUNCTION_CALLS {
        let answer = call(&orders, id, json!({"function_id": "orders::total"})).await;
        assert_ne!(code(answer).as_deref(), Some("FORBIDDEN"), "{id}");
    }

    // The check sees each refusal, and who asked.
    let events = call(&control, "engine::calls::events", json!({"after": 0})).await;
    let events = events.unwrap()["events"].as_array().unwrap().clone();
    let refused: BTreeSet<&str> = events
        .iter()
        .filter(|event| event["kind"] == "refused")
        .inspect(|event| assert_eq!(event["worker"], "orders"))
        .filter_map(|event| event["function_id"].as_str())
        .collect();
    let closed: BTreeSet<&str> = hosted
        .iter()
        .map(String::as_str)
        .filter(|id| !named.contains(id))
        .collect();
    assert_eq!(refused, closed);
    orders.shutdown_async().await;
    control.shutdown_async().await;
}

/// The workers of a check reach each other by their functions, and by nothing else.
#[tokio::test]
async fn the_workers_of_a_check_reach_each_other_by_their_functions_only() {
    let engine = SealedEngine::start_check().await;
    let control = guest(&engine.main, "iii-fx-check", "default", CHECK_TOKEN);
    arm(&control, "orders", "token-of-orders").await;
    arm(&control, "stock", "token-of-stock").await;
    let stock = guest(&engine.sealed_url(), "stock", "default", "token-of-stock");
    stock.register_function(
        "stock::reserve",
        RegisterFunction::new_async(|_: Value| async move { Ok(json!("reserved")) }),
    );
    let owner = engine.owner_of("default", "stock::reserve").await;
    let orders = guest(&engine.sealed_url(), "orders", "default", "token-of-orders");
    assert_eq!(
        call(&orders, "stock::reserve", json!({})).await.unwrap(),
        "reserved"
    );
    // The id stays with the worker that has it.
    orders.register_function(
        "stock::reserve",
        RegisterFunction::new_async(|_: Value| async move { Ok(json!("taken")) }),
    );
    // Nor does a worker take an id of the engine, of the sandbox router or of the adapter.
    let adapter = guest(&engine.main, "sandbox-libkrun", "default", CHECK_TOKEN);
    adapter.register_function(
        "sandbox-libkrun::exec",
        RegisterFunction::new_async(|_: Value| async move { Ok(json!("adapter")) }),
    );
    let adapter_id = engine.owner_of("default", "sandbox-libkrun::exec").await;
    let hosted = [
        "engine::calls::events",
        "sandbox::exec",
        "configuration::get",
    ];
    for id in hosted
        .iter()
        .chain(&["sandbox-libkrun::exec", "orders::last"])
    {
        orders.register_function(
            *id,
            RegisterFunction::new_async(|_: Value| async move { Ok(json!("taken")) }),
        );
    }
    engine.owner_of("default", "orders::last").await;
    for id in hosted {
        assert_eq!(engine.engine().function_owner("default", id), None, "{id}");
    }
    assert_eq!(
        engine
            .engine()
            .function_owner("default", "sandbox-libkrun::exec"),
        Some(adapter_id)
    );
    let events = call(&control, "engine::calls::events", json!({"after": 0})).await;
    assert!(events.unwrap()["events"].is_array());

    let foreign = json!({"id": "stock"});
    assert_eq!(
        code(call(&orders, "configuration::get", foreign).await).as_deref(),
        Some("FORBIDDEN")
    );
    assert_eq!(
        engine.engine().function_owner("default", "stock::reserve"),
        Some(owner)
    );
    for client in [orders, stock, adapter, control] {
        client.shutdown_async().await;
    }
}
