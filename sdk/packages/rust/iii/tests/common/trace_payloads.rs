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
        "features": ["observe.v1", "observe.v2", "local-dispatch.v1"]
    }));
    iii
}

/// Registers `id` (echoing its input) and has the engine confirm it, with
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
    mock.wait_for(
        |m| {
            m.iter()
                .any(|f| f["type"] == "registerfunction" && f["id"] == id)
        },
        WAIT,
    )
    .await;
    mock.send_to_client(json!({
        "type": "functionregistered", "id": id, "namespace": "default",
        "revision": 1, "local_dispatch": true, "observers": observers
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
    let answered =
        |f: &Value| f["type"] == "invocationresult" && f["invocation_id"] == invocation_id;
    mock.wait_for(|m| m.iter().any(answered), WAIT)
        .await
        .into_iter()
        .find(answered)
        .unwrap_or_else(|| panic!("{id} never answered {invocation_id}"))
}
