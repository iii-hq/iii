#![allow(dead_code)]

//! Helpers for the trace-payload tests: a worker on the mock engine, its
//! functions hosted, and the payload events of their finished spans.

use std::time::Duration;

use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{Value, json};

use super::mock_engine::MockEngine;
use iii_helpers::observability::OtelConfig;
use iii_sdk::{
    Error, IIIClient, InitOptions, RegisterFunction, WorkerIdentityMode, register_worker,
};

pub const WAIT: Duration = Duration::from_secs(5);

/// The payload events of each `execute <function>` span, in the order the
/// spans ended: the recorded input's JSON, and whether an output was
/// recorded.
pub fn payload_events(
    exporter: &InMemorySpanExporter,
    function: &str,
) -> Vec<(Option<String>, bool)> {
    exporter
        .get_finished_spans()
        .expect("the exporter")
        .iter()
        .filter(|span| span.name == format!("execute {function}"))
        .map(|span| {
            let input = span
                .events
                .iter()
                .find(|event| event.name == "iii.invocation.input")
                .map(|event| {
                    event
                        .attributes
                        .iter()
                        .find(|kv| kv.key.as_str() == "iii.payload.json")
                        .map(|kv| kv.value.to_string())
                        .unwrap_or_default()
                });
            let output = span
                .events
                .iter()
                .any(|event| event.name == "iii.invocation.output");
            (input, output)
        })
        .collect()
}

pub async fn hosted_worker(mock: &MockEngine) -> IIIClient {
    let iii = register_worker(
        mock.url(),
        InitOptions {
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
        "type": "workerregistered", "worker_id": "w-1",
        "features": ["observe.v1", "observe.v2", "local-dispatch.v1", "fx.context.v1",
                     "fx.function-policy.v1", "fx.publication.v1"]
    }));
    iii
}

/// The `publication_id` of `id`'s registration.
async fn publication_id(mock: &MockEngine, id: &str) -> String {
    let registered = |f: &Value| f["type"] == "registerfunction" && f["id"] == id;
    let frames = mock.wait_for(|m| m.iter().any(registered), WAIT).await;
    let frame = frames.iter().find(|f| registered(f));
    let token = frame.and_then(|f| f["publication_id"].as_str());
    token
        .unwrap_or_else(|| panic!("{id} has no publication_id"))
        .to_string()
}

/// Has the engine confirm the bound function `id`, and returns the
/// `publication_id` that its deliveries carry.
pub async fn confirm_bound(mock: &MockEngine, id: &str) -> String {
    let publication_id = publication_id(mock, id).await;
    mock.send_to_client(json!({
        "type": "functionregistered", "id": id, "namespace": "default", "revision": 1,
        "local_dispatch": true, "observers": [], "publication_id": publication_id
    }));
    publication_id
}

/// Registers `id` with `registration` and has the engine confirm it, with
/// local dispatch on.
pub async fn host(iii: &IIIClient, mock: &MockEngine, id: &str, registration: RegisterFunction) {
    host_with(iii, mock, id, registration, json!([])).await;
}

/// [`host`], with `observers` active on the function: its local calls go
/// through iii's delivery, which evaluates them.
pub async fn host_with(
    iii: &IIIClient,
    mock: &MockEngine,
    id: &str,
    registration: RegisterFunction,
    observers: Value,
) {
    let observed = observers.as_array().is_some_and(|o| !o.is_empty());
    let function = iii.register_function(id, registration);
    let publication_id = publication_id(mock, id).await;
    mock.send_to_client(json!({
        "type": "functionregistered", "id": id, "namespace": "default",
        "revision": 1, "local_dispatch": true, "observers": observers,
        "publication_id": publication_id
    }));
    let deadline = tokio::time::Instant::now() + WAIT;
    while !(function.local_dispatch_active() && function.is_observed() == observed) {
        assert!(tokio::time::Instant::now() < deadline, "{id} never hosted");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub fn echo() -> RegisterFunction {
    RegisterFunction::new(|input: Value| Ok::<_, Error>(input))
}

/// Calls `id` through the engine (an `invokefunction`) and returns its
/// answer (the `invocationresult`); panics when none comes.
pub async fn call_routed(mock: &MockEngine, invocation_id: &str, id: &str, data: Value) -> Value {
    call_routed_in(mock, invocation_id, id, data, None).await
}

/// [`call_routed`], as part of the caller's trace `traceparent`.
pub async fn call_routed_in(
    mock: &MockEngine,
    invocation_id: &str,
    id: &str,
    data: Value,
    traceparent: Option<&str>,
) -> Value {
    mock.send_to_client(json!({
        "type": "invokefunction", "invocation_id": invocation_id,
        "function_id": id, "data": data, "traceparent": traceparent
    }));
    answer_to(mock, invocation_id).await
}

/// The answer (the `invocationresult`) to `invocation_id`; panics when none
/// comes.
pub async fn answer_to(mock: &MockEngine, invocation_id: &str) -> Value {
    let answered =
        |f: &Value| f["type"] == "invocationresult" && f["invocation_id"] == invocation_id;
    mock.wait_for(|m| m.iter().any(answered), WAIT)
        .await
        .into_iter()
        .find(answered)
        .unwrap_or_else(|| panic!("no answer to {invocation_id}"))
}
