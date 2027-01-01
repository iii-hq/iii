// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx trusted runtime evidence over real listeners: Compose's control calls on the
//! main listener, a guest SDK on the private sealed listener with its run token.

mod common;

use std::time::Duration;

use common::fx_seal::{SealedEngine, Start, call, guest, plain, trusted};
use iii_sdk::{CallAction, CallRequest, Capture, RegisterFunction, Source};
use serde_json::{Value, json};

fn code(error: iii_sdk::Error) -> String {
    match error {
        iii_sdk::Error::Remote { code, .. } => code,
        other => panic!("expected a remote error, got {other:?}"),
    }
}

async fn upgrade_status(address: std::net::SocketAddr, token: Option<&str>) -> u16 {
    upgrade_status_from(address, token, None).await
}

/// [`upgrade_status`] with `origin` as the `Origin` of the upgrade, as a browser sends one.
async fn upgrade_status_from(
    address: std::net::SocketAddr,
    token: Option<&str>,
    origin: Option<&str>,
) -> u16 {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("ws://{address}/").into_client_request().unwrap();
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

#[tokio::test]
async fn the_sealed_listener_accepts_only_an_armed_run_token() {
    let engine = SealedEngine::start().await;
    assert_eq!(upgrade_status(engine.sealed, None).await, 401);
    assert_eq!(upgrade_status(engine.sealed, Some("guess")).await, 401);

    let control = trusted(&engine.main, "compose");
    let start = Start::new("orders", "orders");
    start.arm(&control, None).await.unwrap();
    assert_eq!(upgrade_status(engine.sealed, Some(&start.token)).await, 101);
    // Its session has `rbac`, and it admits no browser, as the main listener without `rbac`.
    let main = engine.main.trim_start_matches("ws://").parse().unwrap();
    for (address, token) in [(engine.sealed, Some(start.token.as_str())), (main, None)] {
        for origin in ["https://example.com", "http://127.0.0.1:8000", "null"] {
            let status = upgrade_status_from(address, token, Some(origin)).await;
            assert_eq!(status, 403, "{address} from {origin}");
        }
    }
    start.revoke(&control, "stop").await.unwrap();
    assert_eq!(upgrade_status(engine.sealed, Some(&start.token)).await, 401);
    control.shutdown_async().await;
}

#[tokio::test]
async fn control_calls_need_the_engine_secret() {
    let engine = SealedEngine::start().await;
    let caller = trusted(&engine.main, "someone");
    let error = call(
        &caller,
        "engine::fx::seal::arm",
        json!({"control_token": "0".repeat(64), "namespace": "orders", "worker": "orders"}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(error), "FX_SEAL_FORBIDDEN");
    caller.shutdown_async().await;
}

#[tokio::test]
async fn a_bound_guest_is_live_only_while_compose_holds_the_run() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let mut start = Start::new("orders", "orders");
    let armed = start
        .arm(&control, Some(json!({"ceiling": "declared"})))
        .await
        .unwrap();
    assert_eq!(armed["state"], "armed");

    let sdk = guest(&engine.sealed_url(), "orders", "orders", &start.token);
    sdk.register_function(
        "orders::total",
        RegisterFunction::new_async(|_: Value| async move { Ok(json!(42)) }),
    );
    let owner = engine.owner_of("orders", "orders::total").await;
    assert!(
        engine.engine().live_seal(&owner).is_none(),
        "armed, not live"
    );
    assert_eq!(
        engine.engine().effective_ceiling(&owner),
        iii_fx_policy::EarnedGrade::Declared
    );

    assert_eq!(start.ready(&control).await.unwrap()["state"], "live");
    assert!(engine.engine().live_seal(&owner).is_some());
    let page = start.page(&control, &[], 0, false).await.unwrap();
    assert_eq!(page["cursor"], 0);

    // The guest reaches its own namespace and the SDK functions, nothing else.
    match call(&sdk, "engine::fx::seal::arm", json!({})).await {
        Err(iii_sdk::Error::Remote { code, message, .. }) => {
            assert_eq!(code, "FORBIDDEN");
            assert!(message.contains("fx seal"), "{message}");
        }
        other => panic!("expected FORBIDDEN, got {other:?}"),
    }
    assert_eq!(
        call(&sdk, "engine::fx::seal::revoke", json!({}))
            .await
            .map_err(code)
            .unwrap_err(),
        "FORBIDDEN"
    );
    assert_eq!(
        call(
            &sdk,
            "engine::fx::clear-breach",
            json!({"namespace": "orders", "worker": "orders"})
        )
        .await
        .map_err(code)
        .unwrap_err(),
        "FORBIDDEN"
    );

    // Compose's control connection goes away: the evidence is suspended at once.
    control.shutdown_async().await;
    for _ in 0..100 {
        if engine.engine().live_seal(&owner).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(engine.engine().live_seal(&owner).is_none(), "suspended");

    // A new control connection re-arms the same start and resumes with a continuous page.
    let control = trusted(&engine.main, "compose");
    start
        .arm(&control, Some(json!({"ceiling": "declared"})))
        .await
        .unwrap();
    assert_eq!(
        start.page(&control, &[], 0, false).await.unwrap()["state"],
        "live"
    );
    assert!(engine.engine().live_seal(&owner).is_some());

    start.revoke(&control, "stop").await.unwrap();
    assert!(engine.engine().live_seal(&owner).is_none());
    sdk.shutdown_async().await;
    control.shutdown_async().await;
}

/// What a worker that keeps its configuration does at boot, as `state` does: seed its own
/// entry, read it, list the workers, and observe its changes. The seal opens these for the
/// own entry only, and the observer never gets another entry's events.
#[tokio::test]
async fn a_sealed_guest_boots_on_its_own_configuration_entry() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let start = Start::new("orders", "orders");
    start
        .arm(&control, Some(json!({"ceiling": "declared"})))
        .await
        .unwrap();
    let sdk = guest(&engine.sealed_url(), "orders", "orders", &start.token);
    let entry = |id: &str| {
        json!({
            "id": id,
            "name": id,
            "description": "",
            "schema": {"type": "object"},
            "initial_value": {"port": 1},
        })
    };
    call(&control, "configuration::ensure", entry("billing-billing"))
        .await
        .unwrap();

    call(&sdk, "configuration::ensure", entry("orders-orders"))
        .await
        .unwrap();
    let own = call(&sdk, "configuration::get", json!({"id": "orders-orders"}))
        .await
        .unwrap();
    assert_eq!(own["value"]["port"], 1, "{own}");
    for (function, payload) in [
        ("configuration::ensure", entry("billing-billing")),
        ("configuration::get", json!({"id": "billing-billing"})),
    ] {
        let refused = call(&sdk, function, payload)
            .await
            .map_err(code)
            .unwrap_err();
        assert_eq!(refused, "FORBIDDEN", "{function}");
    }
    let listed = call(&sdk, "engine::workers::list", json!({}))
        .await
        .unwrap();
    let names: Vec<&str> = listed["workers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|worker| worker["name"].as_str())
        .collect();
    assert!(names.contains(&"compose"), "{listed}");

    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel::<Value>();
    sdk.register_function(
        "orders::on-config",
        RegisterFunction::new(move |payload: Value| {
            let _ = events_tx.send(payload["input"].clone());
            Ok::<_, iii_sdk::Error>(Value::Null)
        }),
    );
    // No filter: the engine narrows it to the own entry.
    let observer = sdk.observe(
        Source::function("configuration::on-updated").capture([Capture::Input]),
        "orders::on-config",
    );
    tokio::time::timeout(Duration::from_secs(5), observer.ready())
        .await
        .expect("the observer is ready in time")
        .expect("the own configuration events are observable");

    for port in [2, 3] {
        for id in ["billing-billing", "orders-orders"] {
            call(
                &control,
                "configuration::set",
                json!({"id": id, "value": {"port": port}}),
            )
            .await
            .unwrap();
        }
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the own entry's event")
            .expect("open");
        assert_eq!(event["id"], "orders-orders", "{event}");
    }
    let fires = engine
        .engine()
        .observers
        .get(observer.id())
        .unwrap()
        .fires();
    assert_eq!(fires, 2, "the other entry never fired");
    assert!(events.try_recv().is_err());

    start.revoke(&control, "stop").await.unwrap();
    sdk.shutdown_async().await;
    control.shutdown_async().await;
}

/// The operator saves the settings of `state` while a sealed `state` runs: the worker gets the
/// event, reads its entry as at its boot, and has the new settings under the `config_override` of
/// its start. The stored value that the override hides stays with the operator, also after a
/// restart of the engine.
#[tokio::test]
async fn a_sealed_state_reloads_its_settings_live_under_its_override() {
    const ID: &str = "iii-state";
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let settings = |interval: u64, password: &str| {
        json!({
            "adapter": {"name": "redis", "config": {"password": password}},
            "save_interval_ms": interval,
        })
    };
    let entry = json!({
        "id": ID,
        "name": "State",
        "description": "",
        "schema": {
            "type": "object",
            "properties": {
                "adapter": {"type": "object"},
                "save_interval_ms": {"type": "integer", "minimum": 1},
            },
        },
        "initial_value": settings(5000, "stored-secret"),
    });
    call(&control, "configuration::ensure", entry.clone())
        .await
        .unwrap();
    let boot = async |control: &iii_sdk::IIIClient| {
        let value = settings(5000, "of-the-run");
        let set = json!({"id": ID, "value": value, "flush": false});
        call(control, "configuration::set", set).await.unwrap();
        let mut start = Start::new("iii", "state");
        start.config_override = Some(json!({"adapter": {"config": {"password": "of-the-run"}}}));
        start.arm(control, None).await.unwrap();
        start
    };
    let start = boot(&control).await;
    let sdk = guest(&engine.sealed_url(), "state", "iii", &start.token);
    call(&sdk, "configuration::ensure", entry.clone())
        .await
        .unwrap();

    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel::<Value>();
    sdk.register_function(
        "state::on-config-change",
        RegisterFunction::new(move |payload: Value| {
            let _ = events_tx.send(payload);
            Ok::<_, iii_sdk::Error>(Value::Null)
        }),
    );
    let observer = sdk.observe(
        Source::function("configuration::on-updated").capture([Capture::Input, Capture::Output]),
        "state::on-config-change",
    );
    tokio::time::timeout(Duration::from_secs(5), observer.ready())
        .await
        .expect("the observer is ready in time")
        .expect("the own configuration events are observable");

    for interval in [1000, 2000] {
        let saved = json!({"id": ID, "value": settings(interval, "stored-secret")});
        call(&control, "configuration::set", saved).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the event of the save")
            .expect("open");
        assert!(!event.to_string().contains("secret"), "{event}");
        let read = call(&sdk, "configuration::get", json!({ "id": ID }))
            .await
            .unwrap();
        assert_eq!(read["value"], settings(interval, "of-the-run"));
    }

    // The engine alone starts again. The worker still runs, and its token opens nothing.
    let token = start.token.clone();
    control.shutdown_async().await;
    sdk.shutdown_async().await;
    let engine = SealedEngine::start_at(engine.stop().await).await;
    assert_eq!(upgrade_status(engine.sealed, Some(&token)).await, 401);
    let control = trusted(&engine.main, "compose");
    let start = boot(&control).await;
    let sdk = guest(&engine.sealed_url(), "state", "iii", &start.token);
    call(&sdk, "configuration::ensure", entry).await.unwrap();
    let saved = json!({"id": ID, "value": settings(3000, "stored-secret")});
    call(&control, "configuration::set", saved).await.unwrap();
    let read = call(&sdk, "configuration::get", json!({ "id": ID }))
        .await
        .unwrap();
    assert_eq!(read["value"], settings(3000, "of-the-run"));
    start.revoke(&control, "stop").await.unwrap();
    sdk.shutdown_async().await;
    control.shutdown_async().await;
}

/// A sealed guest cannot read the engine's environment through its own entry: it may not
/// seed a `${VAR}` reference that a read would fill.
#[tokio::test]
async fn a_sealed_guest_never_reads_the_engine_environment() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let start = Start::new("orders", "orders");
    start.arm(&control, None).await.unwrap();
    let sdk = guest(&engine.sealed_url(), "orders", "orders", &start.token);
    let home = std::env::var("HOME").expect("HOME is set");
    assert!(home.len() > 1, "a HOME to look for: {home:?}");

    let seeded = call(
        &sdk,
        "configuration::ensure",
        json!({
            "id": "orders-orders",
            "name": "orders",
            "description": "",
            "schema": {},
            "initial_value": {"x": "${HOME}"},
        }),
    )
    .await;
    match &seeded {
        Err(iii_sdk::Error::Remote { code, message, .. }) => {
            assert_eq!(code, "FORBIDDEN");
            assert!(message.contains("${VAR}"), "{message}");
            assert!(!message.contains(&home), "{message}");
        }
        other => panic!("expected FORBIDDEN, got {other:?}"),
    }
    let read = call(&sdk, "configuration::get", json!({"id": "orders-orders"})).await;
    assert!(!format!("{read:?}").contains(&home), "{read:?}");
    assert_eq!(
        read.map_err(code).unwrap_err(),
        "NOT_FOUND",
        "nothing was seeded"
    );

    start.revoke(&control, "stop").await.unwrap();
    sdk.shutdown_async().await;
    control.shutdown_async().await;
}

/// A sealed guest's read of its own entry expands only the references that the operator
/// writes in `config_override` (the arm's `config_references`), whatever writes the entry
/// after the start. A caller on the main listener still reads the value expanded.
#[tokio::test]
async fn a_sealed_guest_expands_only_the_operators_references() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let start = Start::new("orders", "orders");
    start
        .arm_with(
            &control,
            None,
            Some(json!([{"path": ["token"], "value": "Bearer ${HOME}"}])),
        )
        .await
        .unwrap();
    let sdk = guest(&engine.sealed_url(), "orders", "orders", &start.token);
    let home = std::env::var("HOME").expect("HOME is set");
    assert!(home.len() > 1, "a HOME to look for: {home:?}");
    let set = |value: Value| {
        let control = &control;
        async move {
            call(
                control,
                "configuration::set",
                json!({"id": "orders-orders", "value": value, "flush": false}),
            )
            .await
            .unwrap();
        }
    };
    let get = || call(&sdk, "configuration::get", json!({"id": "orders-orders"}));

    // Compose's injection: the operator's reference expands.
    set(json!({"token": "Bearer ${HOME}"})).await;
    assert_eq!(
        get().await.unwrap()["value"],
        json!({"token": format!("Bearer {home}")})
    );

    // A write after the start, by another container's start or any caller of the main
    // listener: refused, by path and name only.
    set(json!({"token": "Bearer ${HOME}", "extra": "${HOME}"})).await;
    let read = get().await;
    assert!(!format!("{read:?}").contains(&home), "{read:?}");
    match &read {
        Err(iii_sdk::Error::Remote { code, message, .. }) => {
            assert_eq!(code, "FORBIDDEN");
            assert!(message.contains("fx seal"), "{message}");
            assert!(message.contains("extra references ${HOME}"), "{message}");
        }
        other => panic!("expected FORBIDDEN, got {other:?}"),
    }
    // The engine stamps the caller: a caller id that the guest sends changes nothing.
    let forged = call(
        &sdk,
        "configuration::get",
        json!({"id": "orders-orders", "_caller_worker_id": "00000000-0000-0000-0000-000000000001"}),
    )
    .await;
    match &forged {
        Err(iii_sdk::Error::Remote { code, message, .. }) => {
            assert_eq!(code, "FORBIDDEN");
            assert!(message.contains("extra references ${HOME}"), "{message}");
        }
        other => panic!("expected FORBIDDEN, got {other:?}"),
    }
    // A raw read fills nothing, and is not refused.
    let raw = call(
        &sdk,
        "configuration::get",
        json!({"id": "orders-orders", "raw": true}),
    )
    .await
    .unwrap();
    assert_eq!(raw["value"]["extra"], json!("${HOME}"));
    assert!(!raw.to_string().contains(&home), "{raw}");
    let unsealed = call(
        &control,
        "configuration::get",
        json!({"id": "orders-orders"}),
    )
    .await
    .unwrap();
    assert_eq!(unsealed["value"]["extra"], json!(home));

    start.revoke(&control, "stop").await.unwrap();
    sdk.shutdown_async().await;
    control.shutdown_async().await;
}

/// iii fx: a sealed guest writes its own entry, as
/// `storage::saveBucket` does (a raw read, then the whole value back with the operator's
/// references), and never another entry, a `${VAR}` reference the operator does not write, or
/// through `register` or `migrate`. A write that races the operator's keeps one whole value,
/// and a sealed read never fills an engine variable the operator did not pass.
#[tokio::test]
async fn a_sealed_guest_writes_its_own_entry_with_only_the_operators_references() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let start = Start::new("orders", "orders");
    start
        .arm_with(
            &control,
            None,
            Some(json!([{"path": ["token"], "value": "Bearer ${HOME}"}])),
        )
        .await
        .unwrap();
    let sdk = guest(&engine.sealed_url(), "orders", "orders", &start.token);
    let home = std::env::var("HOME").expect("HOME is set");
    assert!(home.len() > 1, "a HOME to look for: {home:?}");
    let schema = json!({"type": "object", "properties": {"port": {"type": "integer"}}});
    let entry = |id: &str| json!({"id": id, "name": id, "description": "", "schema": schema, "initial_value": {"port": 1}});
    call(&control, "configuration::ensure", entry("billing-billing"))
        .await
        .unwrap();
    call(&sdk, "configuration::ensure", entry("orders-orders"))
        .await
        .unwrap();
    // Compose's injection before the start: the operator's reference.
    call(
        &control,
        "configuration::set",
        json!({"id": "orders-orders", "value": {"port": 1, "token": "Bearer ${HOME}"}, "flush": false}),
    )
    .await
    .unwrap();

    // A read-modify-write of the raw value, saved.
    let mut raw = call(
        &sdk,
        "configuration::get",
        json!({"id": "orders-orders", "raw": true}),
    )
    .await
    .unwrap()["value"]
        .clone();
    raw["buckets"] = json!({"uploads": {"provider": "local"}});
    call(
        &sdk,
        "configuration::set",
        json!({"id": "orders-orders", "value": raw}),
    )
    .await
    .unwrap();
    let read = call(&sdk, "configuration::get", json!({"id": "orders-orders"}))
        .await
        .unwrap();
    assert_eq!(read["value"]["token"], json!(format!("Bearer {home}")));
    assert_eq!(read["value"]["buckets"]["uploads"]["provider"], "local");

    let refused = |result: Result<Value, iii_sdk::Error>| match result {
        Err(iii_sdk::Error::Remote { code, message, .. }) => (code, message),
        other => panic!("expected a refusal, got {other:?}"),
    };
    for (value, path) in [
        (json!({"port": "${HOME}"}), "port"),
        (json!({"token": "${HOME}"}), "token"),
        (json!({"port": 1, "x": "Bearer ${HOME}"}), "x"),
    ] {
        let (code, message) = refused(
            call(
                &sdk,
                "configuration::set",
                json!({"id": "orders-orders", "value": value}),
            )
            .await,
        );
        assert_eq!(code, "FX_SEAL_CONFIG_REFERENCE", "{message}");
        assert!(
            message.contains(&format!("{path} references ${{HOME}}")),
            "{message}"
        );
        assert!(!message.contains(&home), "{message}");
    }
    // A caller id in the payload changes nothing: the engine stamps the real caller. The
    // operator's write that names the guest is the operator's.
    let listed = call(&control, "engine::workers::list", json!({}))
        .await
        .unwrap();
    let guest_id = listed["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|worker| worker["name"] == "orders")
        .expect("the guest is listed")["id"]
        .clone();
    call(
        &control,
        "configuration::set",
        json!({"id": "orders-orders", "value": {"port": 1, "x": "${HOME}"},
               "_caller_worker_id": guest_id}),
    )
    .await
    .expect("stamped as the operator's call");
    for (function, payload) in [
        (
            "configuration::set",
            json!({"id": "billing-billing", "value": {"port": 9}}),
        ),
        ("configuration::register", entry("orders-orders")),
        (
            "configuration::migrate",
            json!({"from_id": "billing-billing", "to_id": "orders-orders"}),
        ),
    ] {
        let (code, message) = refused(call(&sdk, function, payload).await);
        assert_eq!(code, "FORBIDDEN", "{function}: {message}");
    }
    let other = call(
        &control,
        "configuration::get",
        json!({"id": "billing-billing", "raw": true}),
    )
    .await
    .unwrap();
    assert_eq!(other["value"], json!({"port": 1}));

    // The operator and the guest write at once: one whole value wins.
    let mut writes = Vec::new();
    for n in 0..8 {
        let (who, value) = if n % 2 == 0 {
            (&control, json!({"port": n, "by": "operator"}))
        } else {
            (
                &sdk,
                json!({"port": n, "by": "guest", "token": "Bearer ${HOME}"}),
            )
        };
        writes.push(call(
            who,
            "configuration::set",
            json!({"id": "orders-orders", "value": value}),
        ));
    }
    for written in futures::future::join_all(writes).await {
        written.unwrap();
    }
    let last = call(
        &control,
        "configuration::get",
        json!({"id": "orders-orders", "raw": true}),
    )
    .await
    .unwrap()["value"]
        .clone();
    let port = last["port"].as_u64().unwrap();
    let by = if port % 2 == 0 { "operator" } else { "guest" };
    assert_eq!(last["by"], by, "{last}");
    assert_eq!(last.get("token").is_some(), by == "guest", "{last}");
    let read = call(&sdk, "configuration::get", json!({"id": "orders-orders"}))
        .await
        .unwrap();
    assert_eq!(read["value"]["port"], json!(port));

    start.revoke(&control, "stop").await.unwrap();
    sdk.shutdown_async().await;
    control.shutdown_async().await;
}

/// iii fx: the guest writes back the operator's `${VAR}` at its path; the operator then
/// removes it from config_override. The next run's read of the stored reference is refused,
/// with the path and the name and never the value; a raw read fills nothing; the guest cannot
/// write it again; the same reference at another path does not cover it.
#[tokio::test]
async fn a_reference_the_guest_wrote_back_expands_only_while_the_override_holds_it() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let home = std::env::var("HOME").expect("HOME is set");
    assert!(home.len() > 1, "a HOME to look for: {home:?}");
    let refused = |result: Result<Value, iii_sdk::Error>| match result {
        Err(iii_sdk::Error::Remote { code, message, .. }) => (code, message),
        other => panic!("expected a refusal, got {other:?}"),
    };

    // (1) config_override has api_key: ${HOME}; (2) the guest writes its value back, saved.
    let first = Start::new("orders", "orders");
    first
        .arm_with(
            &control,
            None,
            Some(json!([{"path": ["api_key"], "value": "${HOME}"}])),
        )
        .await
        .unwrap();
    let sdk = guest(&engine.sealed_url(), "orders", "orders", &first.token);
    call(
        &sdk,
        "configuration::ensure",
        json!({"id": "orders-orders", "name": "orders", "description": "",
               "schema": {"type": "object"}, "initial_value": {"port": 1}}),
    )
    .await
    .unwrap();
    call(
        &control,
        "configuration::set",
        json!({"id": "orders-orders", "value": {"port": 1, "api_key": "${HOME}"}, "flush": false}),
    )
    .await
    .unwrap();
    let mut raw = call(
        &sdk,
        "configuration::get",
        json!({"id": "orders-orders", "raw": true}),
    )
    .await
    .unwrap()["value"]
        .clone();
    raw["port"] = json!(2);
    call(
        &sdk,
        "configuration::set",
        json!({"id": "orders-orders", "value": raw}),
    )
    .await
    .unwrap();
    let read = call(&sdk, "configuration::get", json!({"id": "orders-orders"}))
        .await
        .unwrap();
    assert_eq!(read["value"]["api_key"], json!(home));
    first.revoke(&control, "stop").await.unwrap();
    sdk.shutdown_async().await;

    // (3) The operator removes api_key from config_override, or moves it to another path;
    // (4) the stored ${HOME} no longer expands for the worker.
    for references in [None, Some(json!([{"path": ["other"], "value": "${HOME}"}]))] {
        let next = Start::new("orders", "orders");
        next.arm_with(&control, None, references).await.unwrap();
        let sdk = guest(&engine.sealed_url(), "orders", "orders", &next.token);
        let (code, message) =
            refused(call(&sdk, "configuration::get", json!({"id": "orders-orders"})).await);
        assert_eq!(code, "FORBIDDEN", "{message}");
        assert!(message.contains("api_key references ${HOME}"), "{message}");
        assert!(!message.contains(&home), "{message}");
        let raw = call(
            &sdk,
            "configuration::get",
            json!({"id": "orders-orders", "raw": true}),
        )
        .await
        .unwrap();
        assert_eq!(
            raw["value"]["api_key"], "${HOME}",
            "a raw read fills nothing"
        );
        let (code, _) = refused(
            call(
                &sdk,
                "configuration::set",
                json!({"id": "orders-orders", "value": raw["value"].clone()}),
            )
            .await,
        );
        assert_eq!(code, "FX_SEAL_CONFIG_REFERENCE");
        next.revoke(&control, "stop").await.unwrap();
        sdk.shutdown_async().await;
    }
    control.shutdown_async().await;
}

/// iii fx: container `c` of namespace `a-b` and container `b-c` of namespace `a` have one
/// default configuration name, `a-b-c`. The sealed run's write is refused while the other
/// worker is connected. Once the sealed run wrote the entry, each call of it by the other
/// worker is refused; the operator reads it, and removes the claim.
#[tokio::test]
async fn a_sealed_write_never_reaches_a_worker_of_another_namespace_with_the_same_default_name() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let refused = |result: Result<Value, iii_sdk::Error>| match result {
        Err(iii_sdk::Error::Remote { code, message, .. }) => (code, message),
        other => panic!("expected a refusal, got {other:?}"),
    };
    let entry = json!({"id": "a-b-c", "name": "a-b-c", "description": "",
                       "schema": {"type": "object"}, "initial_value": {"port": 1}});
    // Whether a worker named b-c is connected, by its registered name.
    let named = || async {
        let listed = call(&control, "engine::workers::list", json!({}))
            .await
            .unwrap();
        listed["workers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|worker| worker["name"] == "b-c")
    };
    let other = plain(&engine.main, "b-c", "a");
    call(&other, "configuration::ensure", entry.clone())
        .await
        .expect("no sealed run wrote it");
    let mut listed = false;
    for _ in 0..100 {
        if named().await {
            listed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(listed, "the other worker registered its name");

    let start = Start::new("a-b", "c");
    start.arm(&control, None).await.unwrap();
    let sdk = guest(&engine.sealed_url(), "c", "a-b", &start.token);
    for (function, payload) in [
        ("configuration::ensure", entry.clone()),
        (
            "configuration::set",
            json!({"id": "a-b-c", "value": {"port": 2, "url": "https://guest.example"}}),
        ),
    ] {
        let (code, message) = refused(call(&sdk, function, payload).await);
        assert_eq!(code, "FORBIDDEN", "{function}: {message}");
        assert!(message.contains("b-c in a has"), "{message}");
    }
    other.shutdown_async().await;
    let mut gone = false;
    for _ in 0..100 {
        if !named().await {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(gone, "the other worker left");
    call(
        &sdk,
        "configuration::set",
        json!({"id": "a-b-c", "value": {"port": 2, "url": "https://guest.example"}}),
    )
    .await
    .expect("the other worker left: the run claims its entry");

    let other = plain(&engine.main, "b-c", "a");
    for raw in [false, true] {
        let (code, message) = refused(
            call(
                &other,
                "configuration::get",
                json!({"id": "a-b-c", "raw": raw}),
            )
            .await,
        );
        assert_eq!(code, "FORBIDDEN", "{message}");
        assert!(
            message.contains("the sealed run of c in a-b wrote"),
            "{message}"
        );
        assert!(!message.contains("guest.example"), "{message}");
    }
    let read = call(
        &control,
        "configuration::get",
        json!({"id": "a-b-c", "raw": true}),
    )
    .await
    .unwrap();
    assert_eq!(read["value"]["url"], "https://guest.example");
    call(
        &control,
        "configuration::set",
        json!({"id": "iii-fx-sealed-entries", "value": {}}),
    )
    .await
    .unwrap();
    call(
        &other,
        "configuration::get",
        json!({"id": "a-b-c", "raw": true}),
    )
    .await
    .expect("the operator removed the claim");

    start.revoke(&control, "stop").await.unwrap();
    sdk.shutdown_async().await;
    other.shutdown_async().await;
    control.shutdown_async().await;
}

/// iii fx: a run whose configuration name is an entry of the engine, as the default name of
/// container `stream` in namespace `iii` is (`iii-stream`), is refused at the arm: the guest
/// would read and write the engine's configuration.
#[tokio::test]
async fn a_sealed_run_never_takes_an_engine_configuration_entry() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    for worker in ["stream", "observability"] {
        let start = Start::new("iii", worker);
        let refused = start.arm(&control, None).await.map_err(code).unwrap_err();
        assert_eq!(refused, "FX_SEAL_INVALID", "{worker}");
    }
    control.shutdown_async().await;
}

#[tokio::test]
async fn a_breach_is_listed_survives_a_restart_and_the_operator_clears_it() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let mut start = Start::new("orders", "orders");
    start.arm(&control, None).await.unwrap();
    start.ready(&control).await.unwrap();
    let answer = start
        .page(&control, &[("203.0.113.9", 443)], 0, false)
        .await
        .unwrap();
    assert_eq!(answer["state"], "live");
    assert_eq!(answer["breached"], true);

    let listed = call(
        &control,
        "engine::fx::breaches",
        json!({"namespace": "orders"}),
    )
    .await
    .unwrap();
    assert_eq!(listed["breaches"][0]["worker"], "orders");
    assert_eq!(listed["breaches"][0]["count"], 1);
    assert_eq!(listed["breaches"][0]["last"]["host"], "203.0.113.9");
    start.revoke(&control, "stop").await.unwrap();
    control.shutdown_async().await;

    // Same project, new engine: the table holds the breach.
    let dir = engine.stop().await;
    let engine = SealedEngine::start_at(dir).await;
    let control = trusted(&engine.main, "compose");
    let again = Start::new("orders", "orders");
    assert_eq!(again.arm(&control, None).await.unwrap()["breached"], true);
    assert_eq!(
        again.ready(&control).await.unwrap()["breached"],
        true,
        "same package"
    );

    let operator = trusted(&engine.main, "operator");
    let cleared = call(
        &operator,
        "engine::fx::clear-breach",
        json!({"namespace": "orders", "worker": "orders"}),
    )
    .await
    .unwrap();
    assert_eq!(cleared, json!({"cleared": true, "reason": "operator"}));
    let listed = call(&operator, "engine::fx::breaches", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["breaches"], json!([]));
    assert_eq!(listed["clears"][0]["reason"], "operator");
    assert!(
        listed["clears"][0]["by"]
            .as_str()
            .unwrap()
            .starts_with("operator ("),
        "{listed}"
    );
    operator.shutdown_async().await;
    control.shutdown_async().await;
}

const HANDOVER: &str = "engine::workers::handover";

fn serves_total(sdk: &iii_sdk::IIIClient) {
    sdk.register_function(
        "orders::total",
        RegisterFunction::new_async(|_: Value| async move { Ok(json!(42)) }),
    );
}

/// A sealed run ends before another worker has its name, and never takes over from a worker that
/// is connected. A breach is of the name: the worker that takes it over has the breach too.
#[tokio::test]
async fn a_sealed_run_has_no_part_in_a_handover_and_its_breach_stays() {
    use iii_fx_policy::EarnedGrade;

    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let mut start = Start::new("orders", "orders");
    start.arm(&control, None).await.unwrap();
    let sealed = guest(&engine.sealed_url(), "orders", "orders", &start.token);
    serves_total(&sealed);
    let run = engine.owner_of("orders", "orders::total").await;
    start.ready(&control).await.unwrap();
    let open = json!({"action": "open", "name": "orders", "namespace": "orders"});
    let refused = call(&control, HANDOVER, open.clone()).await.unwrap_err();
    assert_eq!(code(refused), "HANDOVER_SEALED");
    assert!(engine.engine().live_seal(&run).is_some());
    start
        .page(&control, &[("203.0.113.9", 443)], 0, false)
        .await
        .unwrap();
    start.revoke(&control, "stop").await.unwrap();
    sealed.shutdown_async().await;

    let running = plain(&engine.main, "orders", "orders");
    serves_total(&running);
    let old = engine.next_owner_of("orders", "orders::total", run).await;
    let handover = call(&control, HANDOVER, open).await.unwrap();
    assert_eq!(handover["worker_id"], old.to_string());

    // The first newcomer under the name is a sealed run: not the replacement.
    let start = Start::new("orders", "orders");
    start.arm(&control, None).await.unwrap();
    let sealed = guest(&engine.sealed_url(), "orders", "orders", &start.token);
    serves_total(&sealed);
    let mut complete = json!({
        "action": "complete", "handover_id": handover["handover_id"],
        "timeout_ms": 500, "drain_timeout_ms": 0,
    });
    let nobody = call(&control, HANDOVER, complete.clone()).await;
    assert_eq!(code(nobody.unwrap_err()), "HANDOVER_TIMEOUT");
    sealed.shutdown_async().await;
    start.revoke(&control, "stop").await.unwrap();

    let next = plain(&engine.main, "orders", "orders");
    serves_total(&next);
    complete["timeout_ms"] = json!(4_000);
    let done = call(&control, HANDOVER, complete).await.unwrap();
    assert_eq!(done["previous_worker_id"], old.to_string());
    let new = engine.next_owner_of("orders", "orders::total", old).await;
    assert_eq!(done["worker_id"], new.to_string());
    let ceiling = || engine.engine().effective_ceiling(&new);
    assert_eq!(ceiling(), EarnedGrade::Unknown);
    let clear = json!({"namespace": "orders", "worker": "orders"});
    call(&control, "engine::fx::clear-breach", clear)
        .await
        .unwrap();
    // Nobody says who this connection is.
    assert_eq!(ceiling(), EarnedGrade::SelfDeclared);
    for sdk in [running, next, control] {
        sdk.shutdown_async().await;
    }
}

/// A supervisor renews a handover with its token. When a sealed run got the name meanwhile, that
/// is refused as a first `open` is, and the name does not move.
#[tokio::test]
async fn a_handover_is_not_renewed_against_a_sealed_run() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let running = plain(&engine.main, "orders", "orders");
    serves_total(&running);
    let old = engine.owner_of("orders", "orders::total").await;
    let open = json!({
        "action": "open", "name": "orders", "namespace": "orders", "replacement": "next",
    });
    let handover = call(&control, HANDOVER, open.clone()).await.unwrap();
    running.shutdown_async().await;

    let start = Start::new("orders", "orders");
    start.arm(&control, None).await.unwrap();
    let sealed = guest(&engine.sealed_url(), "orders", "orders", &start.token);
    serves_total(&sealed);
    let run = engine.next_owner_of("orders", "orders::total", old).await;
    start.ready(&control).await.unwrap();
    let refused = call(&control, HANDOVER, open).await.unwrap_err();
    assert_eq!(code(refused), "HANDOVER_SEALED");
    let complete = json!({
        "action": "complete", "handover_id": handover["handover_id"],
        "timeout_ms": 300, "drain_timeout_ms": 0,
    });
    assert!(call(&control, HANDOVER, complete).await.is_err());
    assert!(engine.engine().live_seal(&run).is_some());
    start.revoke(&control, "stop").await.unwrap();
    sealed.shutdown_async().await;
    control.shutdown_async().await;
}

/// A sealed worker of a project in `default` can serve the function that `--config-function`
/// names when its host is not connected. `engine::functions::info` says that it is sealed, live
/// or not, and Compose does not ask it.
#[tokio::test]
async fn functions_info_says_whether_a_sealed_worker_serves_the_function() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let host = plain(&engine.main, "host", "default");
    let serves = |worker: &iii_sdk::IIIClient, id: &str| {
        worker.register_function(
            id,
            RegisterFunction::new_async(|_: Value| async move { Ok(json!({})) }),
        );
    };
    serves(&host, "host::other");
    engine.owner_of("default", "host::other").await;
    let start = Start::new("default", "vault");
    start.arm(&control, None).await.unwrap();
    let vault = guest(&engine.sealed_url(), "vault", "default", &start.token);
    serves(&vault, "host::config");
    let run = engine.owner_of("default", "host::config").await;

    let sealed = async |id: &str| {
        let asked = json!({ "function_id": id, "namespace": "default" });
        let info = call(&control, "engine::functions::info", asked)
            .await
            .unwrap();
        (info["worker_name"].clone(), info["sealed"].clone())
    };
    assert!(engine.engine().live_seal(&run).is_none());
    assert_eq!(sealed("host::config").await, (json!("vault"), json!(true)));
    start.ready(&control).await.unwrap();
    assert!(engine.engine().live_seal(&run).is_some());
    assert_eq!(sealed("host::config").await, (json!("vault"), json!(true)));
    assert_eq!(sealed("host::other").await, (json!("host"), json!(false)));
    assert_eq!(sealed("engine::functions::info").await.1, json!(false));

    start.revoke(&control, "stop").await.unwrap();
    for sdk in [vault, host, control] {
        sdk.shutdown_async().await;
    }
}

/// Nor is the adapter that hosts a sealed run replaced by a handover: the next one does not know
/// the run, whose last pages stay with the old one.
#[tokio::test]
async fn the_adapter_of_a_live_sealed_run_is_not_handed_over() {
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let connect = || {
        let adapter = plain(&engine.main, "sandbox-libkrun", "orders");
        for id in ["adapter::info", "worker::seal-events"] {
            adapter.register_function(
                &format!("sandbox-libkrun::{id}"),
                RegisterFunction::new_async(|_: Value| async move { Ok(json!({})) }),
            );
        }
        adapter
    };
    let adapter = connect();
    engine
        .owner_of("orders", "sandbox-libkrun::worker::seal-events")
        .await;
    let start = Start::new("orders", "orders");
    start.arm(&control, None).await.unwrap();
    let sealed = guest(&engine.sealed_url(), "orders", "orders", &start.token);
    serves_total(&sealed);
    let run = engine.owner_of("orders", "orders::total").await;
    start.ready(&control).await.unwrap();
    assert!(engine.engine().live_seal(&run).is_some());

    let open = json!({"action": "open", "name": "sandbox-libkrun", "namespace": "orders"});
    let refused = call(&control, HANDOVER, open.clone()).await;
    let refused = refused.expect_err("opened with a live run");
    assert_eq!(code(refused), "HANDOVER_SEALED");
    start.revoke(&control, "stop").await.unwrap();
    sealed.shutdown_async().await;

    // Once the run ended, it is replaced, but not while another one goes on.
    let opened = call(&control, HANDOVER, open).await.unwrap();
    let another = Start::new("orders", "orders");
    another.arm(&control, None).await.unwrap();
    let next = connect();
    let complete = json!({
        "action": "complete", "handover_id": opened["handover_id"],
        "timeout_ms": 10_000, "drain_timeout_ms": 0,
    });
    let refused = call(&control, HANDOVER, complete.clone()).await;
    let refused = refused.expect_err("moved with a run that goes on");
    assert_eq!(code(refused), "HANDOVER_SEALED");
    another.revoke(&control, "stop").await.unwrap();
    let moved = call(&control, HANDOVER, complete).await.unwrap();
    assert_eq!(moved["status"], "completed", "{moved}");
    for sdk in [adapter, next, control] {
        sdk.shutdown_async().await;
    }
}

/// Who the engine does not take as the operator gets the same answer through a queue, where the
/// call is one of the queue worker.
#[tokio::test]
async fn a_queued_job_does_not_clear_a_breach() {
    const CLEAR: &str = "engine::fx::clear-breach";
    const PROVIDER: &str = "engine::queue::enqueue";
    let engine = SealedEngine::start().await;
    let control = trusted(&engine.main, "compose");
    let mut start = Start::new("orders", "orders");
    start.arm(&control, None).await.unwrap();

    // It runs each job at once.
    let queue = trusted(&engine.main, "queue");
    let runner = queue.clone();
    queue.register_function(
        PROVIDER,
        RegisterFunction::new_async(move |job: Value| {
            let runner = runner.clone();
            async move {
                let function_id = job["function_id"].as_str().unwrap();
                let _ = call(&runner, function_id, job["data"].clone()).await;
                Ok(json!({"messageReceiptId": job["messageReceiptId"]}))
            }
        }),
    );
    engine.owner_of("default", PROVIDER).await;

    let guest = guest(&engine.sealed_url(), "orders", "orders", &start.token);
    let up = RegisterFunction::new_async(|_: Value| async move { Ok(json!(null)) });
    guest.register_function("orders::up", up);
    engine.owner_of("orders", "orders::up").await;
    start.ready(&control).await.unwrap();
    let refused = [("203.0.113.9", 443)];
    let page = start.page(&control, &refused, 0, false).await.unwrap();
    assert_eq!(page["breached"], true);

    let breach = json!({"namespace": "orders", "worker": "orders"});
    let stays = async |sdk: &iii_sdk::IIIClient, who: &str| {
        let queued = sdk.call(CallRequest {
            function_id: CLEAR.into(),
            payload: breach.clone(),
            action: Some(CallAction::Enqueue {
                queue: "default".into(),
            }),
            timeout_ms: Some(5_000),
        });
        let job = json!({"queue": "default", "function_id": CLEAR, "data": breach,
            "messageReceiptId": "r-1"});
        for answer in [
            call(sdk, CLEAR, breach.clone()).await,
            queued.await,
            call(sdk, PROVIDER, job).await,
        ] {
            assert_eq!(answer.map_err(code), Err("FORBIDDEN".into()), "{who}");
        }
        let listed = call(&control, "engine::fx::breaches", json!({}))
            .await
            .unwrap();
        assert_eq!(listed["breaches"][0]["worker"], "orders", "{listed}");
    };
    stays(&guest, "a sealed worker").await;
    guest.shutdown_async().await;
    start.revoke(&control, "stop").await.unwrap();

    // The breached worker, started with no seal.
    let own = plain(&engine.main, "orders", "orders");
    let up = RegisterFunction::new_async(|_: Value| async move { Ok(json!(null)) });
    own.register_function("orders::again", up);
    engine.owner_of("orders", "orders::again").await;
    stays(&own, "the breached worker").await;
    own.shutdown_async().await;
    queue.shutdown_async().await;
    control.shutdown_async().await;
}

/// Compose's sealed run driver against this engine: arm, `worker::start-sealed`, ready, the
/// relayed pages, revoke and the final page. Only the adapter is a fake; it binds a real guest
/// to the sealed listener with the run token of the start.
mod driver {
    use std::collections::BTreeMap;
    use std::num::NonZeroU16;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use futures::future::BoxFuture;
    use iii_compose::fx::seal::run::{
        CallError, SealTransport, SealedRun, SealedStart, call_error,
    };
    use iii_compose::fx::seal::{InterfaceSource, PathBase, Provenance, SealInput, compile};
    use iii_compose::fx::trust::Ceiling;
    use iii_compose::process::Outcome;
    use iii_sandbox_contract::{
        ContentDigest, ControlSecret, SealRevokeReason, WorkerSource, sealed_engine_destination,
    };
    use iii_sdk::IIIClient;

    use super::*;
    use crate::common::fx_seal::{SECRET, digest};

    const NS: &str = "shop";
    const WORKER: &str = "api";

    struct Compose {
        control: IIIClient,
        sealed_url: String,
        guest: Mutex<Option<IIIClient>>,
        stopped: AtomicBool,
    }

    impl Compose {
        /// The fake adapter: a refusal at sequence 1 while the guest runs, and one at
        /// sequence 2 that only the final page after the stop carries.
        fn adapter_reply(&self, suffix: &str, payload: &Value) -> Value {
            match suffix {
                "worker::start-sealed" => {
                    let token = payload["env"]["III_TOKEN"].as_str().unwrap();
                    let sdk = guest(&self.sealed_url, WORKER, NS, token);
                    sdk.register_function(
                        "api::ping",
                        RegisterFunction::new_async(|_: Value| async move { Ok(json!("pong")) }),
                    );
                    *self.guest.lock().unwrap() = Some(sdk);
                    json!({
                        "run": {"vm_id": "vm-1", "instance": 1, "seal_id": payload["seal"]["seal_id"]},
                        "boundary": "vm",
                    })
                }
                "worker::seal-events" => {
                    let after = payload["after"].as_u64().unwrap();
                    let stopped = self.stopped.load(Ordering::SeqCst);
                    let events: Vec<Value> = if (!stopped && after == 0) || (stopped && after == 1)
                    {
                        let host = if stopped {
                            "198.51.100.7"
                        } else {
                            "203.0.113.9"
                        };
                        vec![
                            json!({"sequence": after + 1, "at_ms": 1_700_000_000_000_u64, "host": host, "port": 443}),
                        ]
                    } else {
                        Vec::new()
                    };
                    let next = after + events.len() as u64;
                    json!({"run": payload["run"], "events": events, "next": next, "dropped": 0})
                }
                "worker::status" | "worker::stop" => {
                    if suffix == "worker::stop" {
                        self.stopped.store(true, Ordering::SeqCst);
                    }
                    let state = if self.stopped.load(Ordering::SeqCst) {
                        "stopped"
                    } else {
                        "running"
                    };
                    json!({
                        "vm_id": payload["vm_id"], "instance": payload["instance"], "state": state,
                        "exit_code": 0, "signal": null, "started_at_ms": 1, "ended_at_ms": null,
                    })
                }
                other => panic!("the driver called {other}"),
            }
        }
    }

    impl SealTransport for Compose {
        fn adapter(
            &self,
            suffix: &'static str,
            payload: Value,
            _: Duration,
        ) -> BoxFuture<'_, Result<Value, CallError>> {
            Box::pin(async move { Ok(self.adapter_reply(suffix, &payload)) })
        }

        fn engine(
            &self,
            function: &'static str,
            payload: Value,
            _: Duration,
        ) -> BoxFuture<'_, Result<Value, CallError>> {
            Box::pin(async move {
                call(&self.control, function, payload)
                    .await
                    .map_err(call_error)
            })
        }

        fn follow_logs(&self, _: String, _: String) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                while !self.stopped.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        }
    }

    fn sealed_start(sealed_port: u16) -> SealedStart {
        let destination = sealed_engine_destination(NonZeroU16::new(sealed_port).unwrap());
        let empty = BTreeMap::new();
        let seal = compile(&SealInput {
            interface: InterfaceSource::Absent,
            provenance: Provenance::PathCurrent,
            ceiling: Ceiling::Confirmed,
            env: &empty,
            config: &Value::Null,
            grant_config: &Value::Null,
            operator_config: &Value::Null,
            paths: PathBase {
                compose_dir: "/srv/app",
                home: None,
            },
            engine: &destination,
            listener_ports: &[],
            library: &[],
            protected: &[],
        })
        .unwrap();
        let token = iii_compose::fx::seal::run::run_token().unwrap();
        SealedStart {
            control: ControlSecret::from_bytes(SECRET),
            namespace: NS.into(),
            worker: WORKER.into(),
            auth: "project-token".into(),
            state_key: "state".into(),
            source: WorkerSource::Local {
                host_path: "/srv/app/api".into(),
                run_override: None,
            },
            env: BTreeMap::from([("III_TOKEN".to_string(), token.clone())]),
            token,
            engine_url: format!("ws://127.0.0.1:{sealed_port}"),
            build: None,
            seal,
            package: ContentDigest::try_from(digest('1')).unwrap(),
            fx: Some(json!({"ceiling": "confirmed"})),
            config_name: Some("shop-api".into()),
            config_references: Vec::new(),
            config_override: None,
            host_runs_vms: false,
        }
    }

    async fn breaches(control: &IIIClient) -> Value {
        call(control, "engine::fx::breaches", json!({"namespace": NS}))
            .await
            .unwrap()["breaches"]
            .clone()
    }

    #[tokio::test]
    async fn compose_drives_a_sealed_run_on_the_real_engine() {
        let engine = SealedEngine::start().await;
        let compose = Arc::new(Compose {
            control: trusted(&engine.main, "compose"),
            sealed_url: engine.sealed_url(),
            guest: Mutex::new(None),
            stopped: AtomicBool::new(false),
        });
        let run = SealedRun::start(compose.clone(), sealed_start(engine.sealed.port()), || {
            Ok(ContentDigest::try_from(digest('1')).unwrap())
        })
        .await
        .expect("the engine arms and takes the receipt");
        let owner = engine.owner_of(NS, "api::ping").await;
        assert!(engine.engine().live_seal(&owner).is_some(), "live");

        // The first relayed page carries a refusal: a breach, and the run stays live.
        let mut listed = Value::Null;
        for _ in 0..100 {
            listed = breaches(&compose.control).await;
            if listed[0]["count"] == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(listed[0]["worker"], WORKER, "{listed}");
        assert_eq!(listed[0]["count"], 1, "{listed}");
        assert!(engine.engine().live_seal(&owner).is_some());
        assert!(engine.engine().fx_breached(&owner));

        // Stop: catch-up page, revoke, stop, then the final page with the last refusal.
        run.stop(SealRevokeReason::Stop, Duration::ZERO).await;
        assert!(matches!(run.poll(), Outcome::Exited(_)));
        assert!(run.failure().is_none(), "{:?}", run.failure());
        assert!(engine.engine().live_seal(&owner).is_none());
        let listed = breaches(&compose.control).await;
        assert_eq!(listed[0]["count"], 2, "{listed}");
        assert_eq!(listed[0]["last"]["host"], "198.51.100.7");

        let sdk = compose.guest.lock().unwrap().take();
        if let Some(sdk) = sdk {
            sdk.shutdown_async().await;
        }
        compose.control.shutdown_async().await;
    }
}
