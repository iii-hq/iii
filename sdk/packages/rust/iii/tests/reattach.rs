//! Wire-level test for the reconnect reattach handshake (iii-hq/iii#1975).
//!
//! On reconnect the SDK must present the engine-assigned worker id from the
//! previous connection (via a `reattach` frame) BEFORE replaying its
//! registration batch, so the engine can retire the old connection and the
//! replay lands on a clean slate instead of racing its cleanup. On the first
//! connect there is no prior id, so no reattach is sent.

mod common;

use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use iii_sdk::{Error, InitOptions, RegisterFunction, register_worker};

use common::mock_engine::{MockEngine, count_register, count_type, message_id, message_type};

#[derive(Deserialize, JsonSchema)]
struct GreetInput {
    name: String,
}

fn greet(input: GreetInput) -> Result<String, Error> {
    Ok(format!("Hello, {}", input.name))
}

#[tokio::test]
async fn reattach_sent_on_reconnect_and_precedes_registration_replay() {
    let mock = MockEngine::start().await;
    let iii = register_worker(
        mock.url(),
        InitOptions {
            namespace: Some("orders".into()),
            ..Default::default()
        },
    );
    iii.register_function("reattach::fn", RegisterFunction::new(greet));

    // First connect: the announcement and NO reattach (the SDK has no prior
    // worker id yet).
    let msgs = mock
        .wait_for(
            |m| {
                m.iter()
                    .any(|f| f["function_id"] == "engine::workers::register")
            },
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        count_type(&msgs, "reattach"),
        0,
        "no reattach must be sent on the first connect: {msgs:#?}"
    );

    assert_eq!(msgs[0]["function_id"], "engine::workers::register");
    assert_eq!(msgs[0]["data"]["namespace"], "orders");
    iii.set_namespace("billing");

    // The engine assigns this connection an identity + reattach secret; the
    // function is registered after it.
    mock.send_to_client(
        json!({"type":"workerregistered","worker_id":"w-old","reattach_token":"tok-old"}),
    );
    iii.wait_until_registered(Duration::from_secs(5))
        .await
        .unwrap();
    let msgs = mock
        .wait_for(
            |m| count_register(m, "registerfunction", "reattach::fn") >= 1,
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(count_register(&msgs, "registerfunction", "reattach::fn"), 1);

    // Drop the socket; the SDK reconnects and replays after the new hello.
    // It must now lead with a reattach carrying the previous id.
    mock.clear();
    mock.close_active_connection();
    mock.wait_for(
        |m| {
            m.iter()
                .any(|f| f["function_id"] == "engine::workers::register")
        },
        Duration::from_secs(5),
    )
    .await;
    mock.send_to_client(json!({"type":"workerregistered","worker_id":"w-new"}));

    let msgs = mock
        .wait_for(
            |m| count_register(m, "registerfunction", "reattach::fn") >= 1,
            Duration::from_secs(5),
        )
        .await;

    let reattach_idx = msgs
        .iter()
        .position(|m| message_type(m) == Some("reattach"))
        .expect("a reattach frame must be sent on reconnect");
    let regfn_idx = msgs
        .iter()
        .position(|m| {
            message_type(m) == Some("registerfunction") && message_id(m) == Some("reattach::fn")
        })
        .expect("the function must be replayed on reconnect");

    assert_eq!(reattach_idx, 0);
    assert_eq!(msgs[1]["function_id"], "engine::workers::register");
    assert_eq!(msgs[1]["data"]["namespace"], "billing");
    assert!(
        1 < regfn_idx,
        "reattach must precede the registration replay: {msgs:#?}"
    );
    assert_eq!(
        msgs[reattach_idx]
            .get("previous_worker_id")
            .and_then(|v| v.as_str()),
        Some("w-old"),
        "reattach must carry the previous connection's worker id"
    );
    assert_eq!(
        msgs[reattach_idx]
            .get("reattach_token")
            .and_then(|v| v.as_str()),
        Some("tok-old"),
        "reattach must carry the previous connection's token"
    );

    iii.shutdown_async().await;
}
