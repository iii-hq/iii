//! `current_client` gives the client of the place where the caller runs: the
//! client of the handler, or the only client of the process. A test binary of
//! its own, since the rule counts the clients of the whole process.

mod common;

use std::time::{Duration, Instant};

use iii_helpers::observability::OtelConfig;
use iii_sdk::runtime::{FunctionRef, WorkerMetadata};
use iii_sdk::{
    CallRequest, Error, IIIClient, InitOptions, RegisterFunction, WorkerIdentityMode,
    current_client, register_worker,
};
use serde_json::{Value, json};

use common::mock_engine::MockEngine;

const WAIT: Duration = Duration::from_secs(5);

async fn until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A worker on its own engine, with local dispatch on.
async fn worker(mock: &MockEngine, name: &str) -> IIIClient {
    let iii = register_worker(
        mock.url(),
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
    mock.wait_for(
        |m| {
            m.iter()
                .any(|f| f["function_id"] == "engine::workers::register")
        },
        WAIT,
    )
    .await;
    mock.send_to_client(json!({
        "type": "workerregistered", "worker_id": format!("w-{name}"),
        "features": ["observe.v1", "observe.v2", "local-dispatch.v1"]
    }));
    iii
}

/// A private function that answers with the address of its current client.
async fn where_am_i(mock: &MockEngine, iii: &IIIClient, id: &str) -> FunctionRef {
    let function = iii.register_function(
        id,
        RegisterFunction::new_async(|_: Value| async {
            Ok::<_, Error>(json!(current_client()?.address()))
        })
        .private(),
    );
    mock.wait_for(
        |m| {
            m.iter()
                .any(|f| f["type"] == "registerfunction" && f["id"] == function.id)
        },
        WAIT,
    )
    .await;
    mock.send_to_client(json!({
        "type": "functionregistered", "id": function.id, "namespace": "default",
        "revision": 1, "local_dispatch": true, "observers": [],
    }));
    until("local dispatch", || function.local_dispatch_active()).await;
    function
}

fn message(result: Result<IIIClient, Error>) -> String {
    match result {
        Ok(client) => format!("the client of {}", client.address()),
        Err(error) => error.to_string(),
    }
}

// One test, in order: each step changes the clients of the process.
#[tokio::test]
async fn the_current_client_is_the_one_of_the_place() {
    // No client.
    let none = message(current_client());
    assert!(none.contains("no iii client"), "{none}");

    // One client, out of a handler: it is the one.
    let first_engine = MockEngine::start().await;
    let first = worker(&first_engine, "first").await;
    assert_eq!(
        current_client().expect("one client").address(),
        first.address()
    );

    // Two clients, out of a handler: the SDK does not pick one.
    let second_engine = MockEngine::start().await;
    let second = worker(&second_engine, "second").await;
    assert_ne!(first.address(), second.address());
    let two = message(current_client());
    assert!(two.contains("2 iii clients"), "{two}");

    // In a handler: the client that runs it, also with two in the process.
    let _first_fn = where_am_i(&first_engine, &first, "first::where").await;
    let _second_fn = where_am_i(&second_engine, &second, "second::where").await;
    for (client, id) in [(&first, "first::where"), (&second, "second::where")] {
        let answer = client
            .call(CallRequest::new(id, json!({})))
            .await
            .expect("the local call");
        assert_eq!(answer, json!(client.address()), "{id}");
    }

    // After a shutdown, the process has one client again.
    second.shutdown_async().await;
    assert_eq!(
        current_client().expect("one client").address(),
        first.address()
    );
    first.shutdown_async().await;
}
