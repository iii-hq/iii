//! `current_client`: the client of the handler, else the only client of the
//! process, else an error. A binary of its own, since the rule counts the
//! clients of the whole process; the tests take a lock, so one runs at a time.

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Mutex;

use common::mock_engine::{MockEngine, message_type};
use iii_helpers::observability::OtelConfig;
use iii_sdk::runtime::WorkerMetadata;
use iii_sdk::{
    CallRequest, Error, IIIClient, InitOptions, RegisterFunction, WorkerIdentityMode,
    current_client, current_invocation, register_worker, scope,
};

const WAIT: Duration = Duration::from_secs(10);

static ONE_AT_A_TIME: Mutex<()> = Mutex::const_new(());

/// A client on a fake engine of its own, so its address names it.
struct Made {
    engine: MockEngine,
    client: IIIClient,
}

async fn make(name: &str) -> Made {
    let engine = MockEngine::start().await;
    let client = register_worker(
        engine.url(),
        InitOptions {
            metadata: Some(WorkerMetadata {
                name: name.into(),
                ..WorkerMetadata::default()
            }),
            otel: Some(OtelConfig {
                enabled: Some(false),
                ..OtelConfig::default()
            }),
            identity: WorkerIdentityMode::Explicit,
            ..InitOptions::default()
        },
    );
    Made { engine, client }
}

/// What `current_client` gives: `{"client": <address>}` or `{"error": <message>}`.
fn answer() -> Value {
    match current_client() {
        Ok(client) => json!({ "client": client.address() }),
        Err(error) => json!({ "error": error.to_string() }),
    }
}

/// Registers `function_id` on `made` and runs it once for an invocation from
/// its engine; gives the result of the invocation.
async fn run_in_handler(made: &Made, function_id: &str, handler: RegisterFunction) -> Value {
    let function = made.client.register_function(function_id, handler);
    made.engine
        .wait_for(
            |m| {
                m.iter()
                    .any(|f| message_type(f) == Some("registerfunction") && f["id"] == function_id)
            },
            WAIT,
        )
        .await;
    let invocation_id = uuid::Uuid::new_v4().to_string();
    made.engine.send_to_client(json!({
        "type": "invokefunction", "invocation_id": invocation_id,
        "function_id": function_id, "data": {},
    }));
    let frames = made
        .engine
        .wait_for(
            |m| {
                m.iter().any(|f| {
                    message_type(f) == Some("invocationresult")
                        && f["invocation_id"] == invocation_id
                })
            },
            WAIT,
        )
        .await;
    function.unregister();
    frames
        .into_iter()
        .find(|f| {
            message_type(f) == Some("invocationresult") && f["invocation_id"] == invocation_id
        })
        .unwrap_or_else(|| panic!("no answer to {function_id}"))["result"]
        .clone()
}

fn check(case: &str, got: &Value, expect: &Value, made: &HashMap<String, Made>) {
    if let Some(name) = expect["client"].as_str() {
        let address = made[name].client.address();
        assert_eq!(
            got["client"],
            json!(address),
            "{case}: expected client {name}, got {got}"
        );
    } else {
        let part = expect["error"]
            .as_str()
            .expect("expect has client or error");
        let message = got["error"]
            .as_str()
            .unwrap_or_else(|| panic!("{case}: expected an error, got {got}"));
        assert!(
            message.contains(part),
            "{case}: {message:?} does not contain {part:?}"
        );
    }
}

/// The cases that every SDK runs: `sdk/fixtures/fx/current-client-cases.json`.
#[tokio::test]
async fn the_shared_cases() {
    let _one = ONE_AT_A_TIME.lock().await;
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../fixtures/fx/current-client-cases.json");
    let cases: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let cases = cases["cases"].as_array().unwrap();
    assert!(cases.len() >= 9);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        assert!(
            answer()["error"]
                .as_str()
                .is_some_and(|m| m.contains("no iii client")),
            "{name}: the process has a client before the case"
        );
        let mut made: HashMap<String, Made> = HashMap::new();
        let mut gone: Vec<String> = Vec::new();
        for (index, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            match step["step"].as_str().unwrap() {
                "make" => {
                    let client = step["client"].as_str().unwrap();
                    made.insert(client.into(), make(client).await);
                }
                "shutdown" => {
                    let client = step["client"].as_str().unwrap();
                    made[client].client.shutdown_async().await;
                    gone.push(client.into());
                }
                "ask" => {
                    let got = match step["in_handler_of"].as_str() {
                        None => answer(),
                        Some(client) => {
                            let id = format!("{client}::ask{index}");
                            let handler =
                                RegisterFunction::new(|_: Value| Ok::<_, Error>(answer()));
                            run_in_handler(&made[client], &id, handler).await
                        }
                    };
                    check(name, &got, &step["expect"], &made);
                }
                other => panic!("{name}: unknown step {other}"),
            }
        }
        for (client, made) in &made {
            if !gone.contains(client) {
                made.client.shutdown_async().await;
            }
        }
    }
}

/// A task spawned with `scope` keeps the client of the handler; a task
/// spawned without it is out of the handler.
#[tokio::test]
async fn a_task_spawned_with_scope_keeps_the_client_of_the_handler() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (a, b) = (make("a").await, make("b").await);
    let handler = RegisterFunction::new_async(|_: Value| async {
        let kept = tokio::spawn(scope(current_invocation(), async { answer() }));
        let lost = tokio::spawn(async { answer() });
        Ok::<_, Error>(json!({ "kept": kept.await.unwrap(), "lost": lost.await.unwrap() }))
    });
    let got = run_in_handler(&b, "b::spawn", handler).await;
    assert_eq!(got["kept"]["client"], json!(b.client.address()), "{got}");
    let lost = got["lost"]["error"].as_str().unwrap_or_default();
    assert!(lost.contains("this process has 2 iii clients"), "{got}");
    a.client.shutdown_async().await;
    b.client.shutdown_async().await;
}

/// A handler that a local call runs (no engine on the way) has the client
/// that hosts it.
#[tokio::test]
async fn a_local_call_runs_its_handler_on_the_client_that_hosts_it() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (a, b) = (make("a").await, make("b").await);
    b.engine
        .wait_for(
            |m| {
                m.iter()
                    .any(|f| f["function_id"] == "engine::workers::register")
            },
            WAIT,
        )
        .await;
    b.engine.send_to_client(json!({
        "type": "workerregistered", "worker_id": "w-b",
        "features": ["observe.v1", "observe.v2", "local-dispatch.v1"]
    }));
    let function = b.client.register_function(
        "b::where",
        RegisterFunction::new(|_: Value| Ok::<_, Error>(answer())),
    );
    b.engine
        .wait_for(
            |m| {
                m.iter()
                    .any(|f| message_type(f) == Some("registerfunction") && f["id"] == "b::where")
            },
            WAIT,
        )
        .await;
    b.engine.send_to_client(json!({
        "type": "functionregistered", "id": "b::where", "namespace": "default",
        "revision": 1, "local_dispatch": true, "observers": [],
    }));
    let deadline = std::time::Instant::now() + WAIT;
    while !function.local_dispatch_active() {
        assert!(std::time::Instant::now() < deadline, "local dispatch");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let got = b
        .client
        .call(CallRequest::new("b::where", json!({})))
        .await
        .unwrap();
    assert_eq!(got["client"], json!(b.client.address()), "{got}");
    assert!(
        b.engine
            .received_messages()
            .iter()
            .all(|f| f["function_id"] != "b::where"),
        "the call went through the engine"
    );
    a.client.shutdown_async().await;
    b.client.shutdown_async().await;
}

/// A client made with `IIIClient::new` (not connected) is of the process
/// too, until it is dropped.
#[tokio::test]
async fn a_client_not_connected_counts_until_it_is_dropped() {
    let _one = ONE_AT_A_TIME.lock().await;
    let client = IIIClient::new("ws://127.0.0.1:1");
    assert_eq!(answer()["client"], json!("ws://127.0.0.1:1"));
    drop(client);
    let none = answer()["error"].as_str().unwrap_or_default().to_string();
    assert!(none.contains("no iii client"), "{none}");
}

/// A `register_worker` that panics (a blank namespace) leaves no client: the
/// caller never got it, and the process holds its clients weakly.
#[tokio::test]
async fn a_register_worker_that_panics_leaves_no_client() {
    let _one = ONE_AT_A_TIME.lock().await;
    let panicked = std::panic::catch_unwind(|| {
        register_worker(
            "ws://127.0.0.1:1",
            InitOptions {
                namespace: Some("  ".into()),
                identity: WorkerIdentityMode::Explicit,
                ..InitOptions::default()
            },
        )
    });
    assert!(panicked.is_err(), "a blank namespace panics");
    let none = answer()["error"].as_str().unwrap_or_default().to_string();
    assert!(none.contains("no iii client"), "{none}");
}
