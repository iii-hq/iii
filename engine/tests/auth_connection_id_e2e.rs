//! The auth function is told the id a connection gets (`connection_id`), and
//! the functions that connection calls see the same id as `caller.worker_id`.

mod observe_support;

use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use iii::observer::ObserversConfig;
use observe_support::{
    Client, Setup, TestEngine, connect_query, eventually, in_process, registered, spawn,
    unrestricted_listener,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// What the auth function was asked, and whether the connection was there
/// already.
type Asked = Arc<Mutex<Vec<(Value, bool)>>>;

async fn engine() -> (TestEngine, Asked) {
    let t = spawn(Setup {
        observers: ObserversConfig::default(),
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "expose_functions": ["match(\"*\")"],
        })),
        ..Setup::default()
    })
    .await;
    let asked = Asked::default();
    let (record, workers) = (asked.clone(), t.engine.worker_registry.clone());
    in_process(&t.engine, "test::auth", move |input| {
        let there = input["connection_id"]
            .as_str()
            .is_some_and(|id| workers.get_worker(&Uuid::parse_str(id).unwrap()).is_some());
        let scoped = input["query_params"].get("scoped").is_some();
        record.lock().unwrap().push((input, there));
        if scoped {
            json!({ "namespaces": { "orders": ["*"] } })
        } else {
            json!({})
        }
    });
    (t, asked)
}

#[tokio::test]
async fn the_auth_function_knows_the_callers_id_before_the_connection_is_there() {
    let (t, asked) = engine().await;
    let open = unrestricted_listener(&t).await;
    let mut files = Client::connect(open, "files", true).await;
    files.register_function("files::read").await;
    registered(&t.engine, "default", "files::read").await;

    // The same client twice, as after a reconnect: two connections, two ids.
    // What it claims in the request changes nothing.
    let claimed = Uuid::new_v4().to_string();
    let query = format!("connection_id={claimed}");
    let mut ids = Vec::new();
    for _ in 0..2 {
        let mut client = connect_query(&t, "client", true, &query).await;
        let (input, there) = asked.lock().unwrap().last().unwrap().clone();
        let id = input["connection_id"].as_str().unwrap().to_string();
        assert!(!there, "the connection was there before it was admitted");
        assert_eq!(id, client.worker_id.to_string());
        client.call("files::read", json!({})).await;
        let invoke = files.invoked("files::read").await;
        assert_eq!(invoke["caller"]["worker_id"], id, "{invoke}");
        ids.push(id);
    }
    assert_ne!(ids[0], ids[1]);
    assert!(!ids.contains(&claimed));
}

/// A worker that is told every id that is gone, as `watcher::gone`.
async fn watcher(t: &TestEngine) -> Client {
    let open = unrestricted_listener(t).await;
    let mut watcher = Client::connect(open, "watcher", true).await;
    watcher.register_function("watcher::gone").await;
    registered(&t.engine, "default", "watcher::gone").await;
    watcher
        .observe_active(json!({
            "id": "gone",
            "source": {
                "function_id": "engine::on-workers-changed",
                "capture": ["input"],
                "filters": { "input.event": { "$eq": "worker_disconnected" } },
            },
            "target": { "function_id": "watcher::gone" },
        }))
        .await;
    watcher
}

/// The auth function admits it and the engine doesn't, for its namespace
/// (`billing`). Whoever noted the id learns that it's gone.
#[tokio::test]
async fn a_connection_refused_after_the_auth_function_is_reported_as_gone() {
    let (t, asked) = engine().await;
    let mut watcher = watcher(&t).await;
    let url = format!(
        "ws://127.0.0.1:{}/?scoped=1&iii_worker_namespace=YmlsbGluZw",
        t.port
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let gone = watcher.invoked("watcher::gone").await;
    let (input, _) = asked.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        gone["data"]["input"]["worker_id"], input["connection_id"],
        "{gone}"
    );
    let answer = socket.next().await.unwrap().unwrap();
    assert!(
        answer.to_text().unwrap().contains("NAMESPACE_FORBIDDEN"),
        "{answer}"
    );
}

/// Asked by another client, both under RBAC and neither with a process id.
#[tokio::test]
async fn is_connected_follows_a_connection_the_list_leaves_out() {
    let (t, _) = engine().await;
    let mut watcher = watcher(&t).await;

    let page = connect_query(&t, "page", true, "").await;
    let mut asker = connect_query(&t, "asker", true, "").await;
    let id = page.worker_id.to_string();
    let question = json!({ "worker_id": id });

    let call = asker.call("engine::workers::list", json!({})).await;
    let list = asker.result(call).await;
    assert!(list["result"]["workers"].is_array(), "{list}");
    assert!(!list.to_string().contains(&id), "{list}");
    let call = asker
        .call("engine::workers::is-connected", question.clone())
        .await;
    let answer = asker.result(call).await;
    assert_eq!(answer["result"], json!({ "connected": true }), "{answer}");

    page.disconnect().await;
    let gone = watcher.invoked("watcher::gone").await;
    assert_eq!(gone["data"]["input"]["worker_id"], id, "{gone}");
    let call = asker.call("engine::workers::is-connected", question).await;
    let answer = asker.result(call).await;
    assert_eq!(answer["result"], json!({ "connected": false }), "{answer}");

    let call = asker
        .call(
            "engine::workers::is-connected",
            json!({ "worker_id": "page" }),
        )
        .await;
    let refused = asker.result(call).await;
    assert_eq!(refused["error"]["code"], "INVALID_ARGUMENTS", "{refused}");
}

/// `/otel` makes no calls, so there is no id to tell.
#[tokio::test]
async fn a_telemetry_connection_has_no_id() {
    let (t, asked) = engine().await;
    let url = format!("ws://127.0.0.1:{}/otel", t.port);
    let _socket = tokio_tungstenite::connect_async(url).await.unwrap();
    assert!(eventually(|| !asked.lock().unwrap().is_empty()).await);
    let (input, _) = asked.lock().unwrap()[0].clone();
    assert!(input.get("ip_address").is_some());
    assert!(input.get("connection_id").is_none(), "{input}");
}
