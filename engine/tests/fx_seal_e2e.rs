// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! iii fx trusted runtime evidence over real listeners: Compose's control calls on the
//! main listener, a guest SDK on the private sealed listener with its run token.

mod common;

use std::time::Duration;

use common::fx_seal::{SealedEngine, Start, call, guest, trusted};
use iii_sdk::RegisterFunction;
use serde_json::{Value, json};

fn code(error: iii_sdk::Error) -> String {
    match error {
        iii_sdk::Error::Remote { code, .. } => code,
        other => panic!("expected a remote error, got {other:?}"),
    }
}

async fn upgrade_status(address: std::net::SocketAddr, token: Option<&str>) -> u16 {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("ws://{address}/").into_client_request().unwrap();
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
    assert_eq!(
        call(&sdk, "engine::workers::list", json!({}))
            .await
            .map_err(code)
            .unwrap_err(),
        "FORBIDDEN"
    );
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
    let dir = engine.dir;
    drop(engine.builder);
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
