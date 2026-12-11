//! iii fx: the ceiling that compose gives the worker in `III_FX`, on the
//! `engine::workers::register` frame.
//!
//! Wire-level, against the in-process mock: no engine needed. Every case runs
//! in one test: `III_FX` is process-wide state, and cargo runs tests in
//! threads. The parse cases that every SDK runs are in `src/fx_env.rs`.

mod common;

use std::time::Duration;

use serde_json::{Value, json};

use iii_helpers::observability::OtelConfig;
use iii_sdk::{IIIClient, InitOptions, WorkerIdentityMode, register_worker};

use common::mock_engine::MockEngine;

const WAIT: Duration = Duration::from_secs(5);

fn worker(mock: &MockEngine, identity: WorkerIdentityMode) -> IIIClient {
    register_worker(
        mock.url(),
        InitOptions {
            otel: Some(OtelConfig {
                enabled: Some(false),
                ..OtelConfig::default()
            }),
            identity,
            ..InitOptions::default()
        },
    )
}

/// The data of each `engine::workers::register` frame, once there are `count`.
async fn registers(mock: &MockEngine, count: usize) -> Vec<Value> {
    let is_register = |m: &&Value| m["function_id"] == "engine::workers::register";
    let frames = mock
        .wait_for(|m| m.iter().filter(is_register).count() >= count, WAIT)
        .await;
    let data: Vec<Value> = frames
        .iter()
        .filter(is_register)
        .map(|m| m["data"].clone())
        .collect();
    assert_eq!(data.len(), count, "engine::workers::register frames");
    data
}

fn set_fx(value: Option<&str>) {
    // SAFETY: the only test of this binary; no other thread reads the
    // environment while it changes.
    unsafe {
        match value {
            Some(value) => std::env::set_var("III_FX", value),
            None => std::env::remove_var("III_FX"),
        }
    }
}

#[tokio::test]
async fn iii_fx_on_the_register_frame() {
    let previous = std::env::var("III_FX").ok();

    // Sent beside `isolation`, read once at the start: the reconnect sends the
    // same `fx` after the variable changed.
    set_fx(Some(r#"{"ceiling":"self-declared"}"#));
    let mock = MockEngine::start().await;
    let iii = worker(&mock, WorkerIdentityMode::Managed);
    let first = registers(&mock, 1).await;
    assert_eq!(first[0]["fx"], json!({ "ceiling": "self-declared" }));
    set_fx(Some(r#"{"ceiling":"confirmed"}"#));
    mock.close_active_connection();
    let both = registers(&mock, 2).await;
    assert_eq!(both[1]["fx"], json!({ "ceiling": "self-declared" }));
    iii.shutdown_async().await;

    // The identity mode does not change it, as for `III_ISOLATION`.
    set_fx(Some(r#"{"ceiling":"declared"}"#));
    let mock = MockEngine::start().await;
    let iii = worker(&mock, WorkerIdentityMode::Explicit);
    assert_eq!(
        registers(&mock, 1).await[0]["fx"],
        json!({ "ceiling": "declared" })
    );
    iii.shutdown_async().await;

    // Not set: no `fx` key.
    set_fx(None);
    let mock = MockEngine::start().await;
    let iii = worker(&mock, WorkerIdentityMode::Managed);
    let data = registers(&mock, 1).await;
    assert!(data[0].get("fx").is_none(), "{}", data[0]);
    iii.shutdown_async().await;

    // A bad value stops the worker at the start, before it connects.
    set_fx(Some(r#"{"ceiling":"confirmed","tiers":{}}"#));
    let mock = MockEngine::start().await;
    let started = std::panic::catch_unwind(|| worker(&mock, WorkerIdentityMode::Managed));
    let message = started.err().expect("a bad III_FX must stop the worker");
    let message = message
        .downcast_ref::<String>()
        .cloned()
        .unwrap_or_default();
    assert!(
        message.contains(r#"III_FX has an unknown key "tiers""#),
        "{message}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mock.received_messages().is_empty());

    set_fx(previous.as_deref());
}
