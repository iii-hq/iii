//! End-to-end proof that a session scoped to some namespaces can't run a worker
//! in another one: the engine refuses the declaration with `NAMESPACE_FORBIDDEN`
//! and closes the connection, instead of leaving the worker serving from
//! `default`.
//!
//! The worker announces itself the way the SDKs do, with a fire-and-forget
//! `engine::workers::register` (no invocation id), so an invocation error alone
//! would never be read.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use iii::engine::{Engine, EngineTrait, Handler, RegisterFunctionRequest};
use iii::function::FunctionResult;
use iii::protocol::ErrorBody;
use iii::workers::engine_fn::EngineFunctionsWorker;
use iii::workers::traits::Worker;
use iii::workers::worker::WorkerManager;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;

type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
type HandlerFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = FunctionResult<Option<Value>, ErrorBody>> + Send>,
>;

/// An engine whose auth function scopes every session to the `orders` namespace.
async fn spawn_scoped_engine() -> (u16, Arc<Engine>) {
    iii::workers::observability::metrics::ensure_default_meter();

    let probe = TcpListener::bind("127.0.0.1:0").await.expect("bind probe");
    let port = probe.local_addr().expect("local_addr").port();
    drop(probe);

    let engine = Arc::new(Engine::new());
    engine.register_function_handler(
        RegisterFunctionRequest {
            function_id: "test::auth".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
        },
        Handler::new(|input: Value| {
            Box::pin(async move {
                let mut grants = json!({ "namespaces": { "orders": ["*"] } });
                if input["headers"]["x-test-session"] == "calls-only" {
                    grants["forbidden_functions"] = json!(["engine::workers::register"]);
                }
                if input["headers"]["x-test-session"] == "default-only" {
                    grants["namespaces"] = json!({ "default": ["*"] });
                }
                FunctionResult::Success(Some(grants))
            }) as HandlerFuture
        }),
    );

    let engine_fn = EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .expect("create EngineFunctionsWorker");
    engine_fn
        .initialize()
        .await
        .expect("initialize EngineFunctionsWorker");
    engine_fn.register_functions(engine.clone());

    let manager = WorkerManager::create(
        engine.clone(),
        Some(json!({
            "port": port,
            "host": "127.0.0.1",
            "rbac": { "auth_function_id": "test::auth" },
        })),
    )
    .await
    .expect("create WorkerManager");

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    manager
        .start_background_tasks(shutdown_rx, shutdown_tx)
        .await
        .expect("start WorkerManager");

    (port, engine)
}

async fn connect(port: u16) -> Client {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/"))
        .await
        .expect("connect to / should succeed");
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("WorkerRegistered should arrive")
        .expect("stream should yield")
        .expect("frame should decode");
    let msg: Value = serde_json::from_str(frame.to_text().expect("text frame")).expect("json");
    assert_eq!(msg["type"], "workerregistered");
    ws
}

/// `engine::workers::register` the way the SDKs send it: void, no invocation id.
async fn announce(ws: &mut Client, name: &str, namespace: &str) {
    ws.send(WsMessage::Text(
        json!({
            "type": "invokefunction",
            "function_id": "engine::workers::register",
            "data": { "runtime": "node", "name": name, "namespace": namespace },
            "action": { "type": "void" },
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send engine::workers::register");
}

/// The next `registrationrejected` frame, then whether the engine closed the socket.
async fn rejection_then_close(ws: &mut Client) -> (Option<Value>, bool) {
    let mut rejection = None;
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(WsMessage::Text(text))) => {
                    let msg: Value = serde_json::from_str(&text).expect("json");
                    if msg["type"] == "registrationrejected" {
                        rejection = Some(msg);
                    }
                }
                Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => return true,
                Some(Ok(_)) => {}
            }
        }
    })
    .await
    .unwrap_or(false);
    (rejection, closed)
}

#[tokio::test]
async fn a_namespace_outside_the_session_scope_is_rejected_and_closed() {
    let (port, _engine) = spawn_scoped_engine().await;
    let mut ws = connect(port).await;

    announce(&mut ws, "billing", "billing").await;

    let (rejection, closed) = rejection_then_close(&mut ws).await;
    let rejection = rejection.expect("the worker must receive RegistrationRejected");
    assert_eq!(rejection["code"], "NAMESPACE_FORBIDDEN");
    assert_eq!(rejection["namespace"], "billing");
    assert_eq!(rejection["worker_name"], "billing");
    assert!(
        closed,
        "the engine must close the rejected worker's connection"
    );
}

#[tokio::test]
async fn the_upgrade_declaration_is_checked_before_a_reattach_can_run() {
    let (port, _) = spawn_scoped_engine().await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!(
        "ws://127.0.0.1:{port}/?iii_worker_namespace=YmlsbGluZw"
    ))
    .await
    .unwrap();
    let (rejection, closed) = rejection_then_close(&mut ws).await;
    let rejection = rejection.expect("upgrade declaration refused");
    assert_eq!(rejection["code"], "NAMESPACE_FORBIDDEN");
    assert_eq!(rejection["namespace"], "billing");
    assert!(closed);
}

#[tokio::test]
async fn denied_worker_admission_preserves_the_serving_connection() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let (port, engine) = spawn_scoped_engine().await;
    let mut current = connect(port).await;
    announce(&mut current, "orders-worker", "orders").await;
    let id = "orders::status";
    current
        .send(WsMessage::text(
            json!({"type":"registerfunction", "id":id}).to_string(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.functions.get("orders", id).is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let owner = engine
        .worker_registry
        .list_workers()
        .into_iter()
        .find(|worker| worker.name.as_deref() == Some("orders-worker"))
        .unwrap();
    for declared in [true, false] {
        let mut req = format!("ws://127.0.0.1:{port}/")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("x-test-session", "calls-only".parse().unwrap());
        if declared {
            req.headers_mut().insert(
                iii_sdk::protocol::WORKER_NAMESPACE_HEADER,
                "b3JkZXJz".parse().unwrap(),
            );
        }
        let (mut candidate, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        if !declared {
            // A headerless client may connect to make calls. Admission is only
            // required when it presents the legitimate previous identity.
            candidate
                .send(WsMessage::text(
                    json!({"type":"reattach", "previous_worker_id":owner.id, "reattach_token":owner.reattach_token}).to_string(),
                ))
                .await
                .unwrap();
        }
        let (rejection, closed) = rejection_then_close(&mut candidate).await;
        assert_eq!(rejection.unwrap()["code"], "FORBIDDEN");
        assert!(closed);
    }
    let call =
        engine.call_with_metadata_ns(iii::engine::Cause::unknown(), "orders", id, json!({}), None);
    let serve = async {
        while let Some(Ok(WsMessage::Text(text))) = current.next().await {
            let msg: Value = serde_json::from_str(&text).unwrap();
            if msg["type"] == "invokefunction" && msg["function_id"] == id {
                current.send(WsMessage::text(json!({"type":"invocationresult", "invocation_id":msg["invocation_id"], "function_id":id, "result":"still serving"}).to_string())).await.unwrap();
                return;
            }
        }
        panic!("original socket closed");
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(call, serve) })
            .await
            .unwrap();
    assert_eq!(result.unwrap(), Some(json!("still serving")));
}

/// After an engine restart a legacy call-only client can present an obsolete
/// worker id. Nothing can be transferred, but it may still use its call grants.
#[tokio::test]
async fn a_legacy_call_only_session_can_call_after_a_stale_reattach() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let (port, engine) = spawn_scoped_engine().await;
    let id = "orders::status";
    engine.register_function_handler_ns(
        "orders",
        RegisterFunctionRequest {
            function_id: id.into(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
        },
        Handler::new(|_: Value| async { FunctionResult::Success(Some(json!("available"))) }),
    );
    let mut req = format!("ws://127.0.0.1:{port}/")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("x-test-session", "calls-only".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let call = uuid::Uuid::new_v4();
    for msg in [
        json!({"type":"reattach", "previous_worker_id":uuid::Uuid::new_v4(), "reattach_token":"retired"}),
        json!({"type":"invokefunction", "invocation_id":call, "namespace":"orders", "function_id":id, "data":{}}),
    ] {
        ws.send(WsMessage::text(msg.to_string())).await.unwrap();
    }
    let response = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let WsMessage::Text(text) = frame {
                let msg: Value = serde_json::from_str(&text).unwrap();
                assert_ne!(msg["type"], "registrationrejected");
                if msg["invocation_id"] == json!(call) {
                    return msg;
                }
            }
        }
        panic!("call-only connection closed");
    })
    .await
    .unwrap();
    assert_eq!(response["result"], "available");
}

/// The attack the fix must stop: register a function while the namespace is still
/// pending, announce a forbidden namespace, then never close. The buffered
/// registration must not drain into `default` when the grace timer fires.
#[tokio::test]
async fn a_rejected_worker_that_ignores_close_never_registers_into_default() {
    let (port, engine) = spawn_scoped_engine().await;
    engine.set_registration_namespace_grace_ms(100);
    let mut ws = connect(port).await;

    ws.send(WsMessage::Text(
        json!({ "type": "registerfunction", "id": "billing::charge" })
            .to_string()
            .into(),
    ))
    .await
    .expect("send registerfunction");
    announce(&mut ws, "billing", "billing").await;

    // Hold the socket without reading or closing, well past the grace.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        engine.functions.get("default", "billing::charge").is_none(),
        "a rejected worker's buffered registration must not land in default"
    );
    drop(ws);
}

#[tokio::test]
async fn a_namespace_inside_the_session_scope_registers() {
    let (port, engine) = spawn_scoped_engine().await;
    let mut ws = connect(port).await;

    announce(&mut ws, "api", "orders").await;

    let registered = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let found = engine.worker_registry.list_workers().iter().any(|w| {
                w.name.as_deref() == Some("api") && w.namespace.as_deref() == Some("orders")
            });
            if found {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(registered.is_ok(), "a permitted namespace must register");

    let _ = ws.close(None).await;
}

/// A register sent as an array carries the caller id, and the namespace, where
/// neither the engine's stamp nor the session's scope check looks. It would
/// rename another connection, or declare a namespace that was not granted.
#[tokio::test]
async fn a_register_sent_as_an_array_is_refused() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let (port, engine) = spawn_scoped_engine().await;
    let id_of = |name: &str| {
        engine
            .worker_registry
            .list_workers()
            .into_iter()
            .find(|worker| worker.name.as_deref() == Some(name))
            .map(|worker| worker.id)
    };
    let mut victim = connect(port).await;
    announce(&mut victim, "orders-worker", "orders").await;
    let victim_id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(id) = id_of("orders-worker") {
                return id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the victim registers");

    let mut req = format!("ws://127.0.0.1:{port}/")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("x-test-session", "default-only".parse().unwrap());
    let (mut intruder, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    for (n, namespace) in ["default", "billing"].into_iter().enumerate() {
        let invocation_id = format!("00000000-0000-4000-8000-00000000000{n}");
        // The fields of the input in the order they are declared.
        let data = json!([
            victim_id,
            "node",
            null,
            "renamed",
            null,
            null,
            null,
            null,
            null,
            namespace,
            []
        ]);
        intruder
            .send(WsMessage::text(
                json!({
                    "type": "invokefunction",
                    "invocation_id": invocation_id,
                    "function_id": "engine::workers::register",
                    "data": data,
                })
                .to_string(),
            ))
            .await
            .unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(frame)) = intruder.next().await {
                let Ok(text) = frame.to_text() else { continue };
                let msg: Value = serde_json::from_str(text).unwrap_or_default();
                if msg["type"] == "invocationresult" && msg["invocation_id"] == invocation_id {
                    return msg;
                }
            }
            panic!("the intruder's socket closed");
        })
        .await
        .expect("an answer in time");
        assert_eq!(answer["error"]["code"], "deserialization_error", "{answer}");
    }
    assert_eq!(id_of("orders-worker"), Some(victim_id));
    assert_eq!(id_of("renamed"), None);
}
