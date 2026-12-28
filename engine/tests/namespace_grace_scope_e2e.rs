//! A session whose auth function scopes it to namespaces without `default`
//! registers nothing in `default`, also when it never declares a namespace.

mod observe_support;

use std::time::Duration;

use observe_support::{Client, Setup, TestEngine, in_process, registered, spawn};
use serde_json::json;

async fn scoped_engine() -> TestEngine {
    let t = spawn(Setup {
        rbac: Some(json!({ "auth_function_id": "test::auth" })),
        namespace_grace_ms: Some(100),
        ..Setup::default()
    })
    .await;
    in_process(&t.engine, "test::auth", |input| {
        let namespace = input["query_params"]["namespace"][0]
            .as_str()
            .unwrap_or("orders");
        json!({ "namespaces": { namespace: ["*"] } })
    });
    t
}

#[tokio::test]
async fn a_scoped_session_that_never_declares_a_namespace_registers_nothing_in_default() {
    let t = scoped_engine().await;
    let mut client = Client::open(t.port, "client").await;
    client.register_function("billing::charge").await;
    client
        .send(json!({
            "type": "observe",
            "id": "held",
            "source": { "function_id": "billing::paid", "namespace": "orders" },
            "target": { "function_id": "billing::charge", "namespace": "orders" },
        }))
        .await;
    // Well past the grace period, and once more after it.
    tokio::time::sleep(Duration::from_millis(500)).await;
    client.register_function("billing::refund").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    for id in ["billing::charge", "billing::refund"] {
        assert!(
            t.engine.functions.get("default", id).is_none(),
            "a session scoped to `orders` registered `{id}` in `default`"
        );
    }

    assert!(!client.has_seen(|f| f["type"] == "observeresult"));

    // All were held, and go where the session may register.
    client
        .send(json!({
            "type": "invokefunction",
            "function_id": "engine::workers::register",
            "data": { "runtime": "test", "name": "client", "namespace": "orders" },
            "action": { "type": "void" },
        }))
        .await;
    registered(&t.engine, "orders", "billing::charge").await;
    registered(&t.engine, "orders", "billing::refund").await;
    let held = client
        .expect("observeresult", |f| {
            f["type"] == "observeresult" && f["id"] == "held"
        })
        .await;
    assert_eq!(held["error"], serde_json::Value::Null, "{held}");
}

/// A client that only calls never declares a namespace either.
#[tokio::test]
async fn a_scoped_session_that_only_calls_stays_connected() {
    let t = scoped_engine().await;
    let mut client = Client::open(t.port, "client").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let call = client.call("orders::anything", json!({})).await;
    client.result(call).await;
}

/// The fallback stays for a session that may use `default`.
#[tokio::test]
async fn a_session_that_may_use_default_still_falls_back_to_it() {
    let t = scoped_engine().await;
    let mut client = Client::open_query(t.port, "client", "namespace=default").await;
    client.register_function("billing::charge").await;
    registered(&t.engine, "default", "billing::charge").await;
}
