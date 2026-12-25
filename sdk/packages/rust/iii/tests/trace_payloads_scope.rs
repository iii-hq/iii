//! A `trace_payloads_when` predicate runs inside the invocation scope, as the
//! handler does: what it calls keeps the limits (`fx_context`) of the call. A
//! test binary of its own: it installs the process's tracer provider.

mod common;

use std::sync::{Arc, Mutex};

use futures_util::FutureExt;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SimpleSpanProcessor};
use serde_json::{Value, json};

use common::mock_engine::MockEngine;
use common::trace_payloads::{WAIT, answer_to, confirm, echo, host, hosted_worker};
use iii_sdk::{CallAction, CallRequest, Error, RegisterFunction};

const REFERENCE: &str = "44444444-0000-4000-8000-000000000000";
const INVOCATION: &str = "55555555-0000-4000-8000-000000000000";

/// The call of `function_id` that the worker sends to the engine.
async fn sent_call(mock: &MockEngine, function_id: &str) -> Value {
    let is_call = |f: &Value| f["type"] == "invokefunction" && f["function_id"] == function_id;
    let frames = mock.wait_for(|m| m.iter().any(is_call), WAIT).await;
    let call = frames.into_iter().find(is_call);
    call.unwrap_or_else(|| panic!("no call of {function_id} reached the engine"))
}

#[tokio::test]
async fn a_predicate_runs_inside_the_invocation_scope() {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_span_processor(SimpleSpanProcessor::new(exporter))
        .build();
    opentelemetry::global::set_tracer_provider(provider);
    // SAFETY: the only test of this binary, before it starts a worker.
    unsafe { std::env::remove_var("III_DISABLE_TRACE_PAYLOADS") };

    let mock = MockEngine::start().await;
    let iii = hosted_worker(&mock).await;
    // Of this worker: a call with no limits runs it here.
    host(&iii, &mock, "tp::target", echo()).await;

    let seen = Arc::new(Mutex::new(Vec::new()));
    let task = Arc::new(Mutex::new(None));
    let predicate = {
        let (iii, seen, task) = (iii.clone(), seen.clone(), task.clone());
        move |input: &Value| {
            let invocation = iii_sdk::current_invocation();
            let id = invocation.as_ref().map(|ctx| ctx.function_id.clone());
            seen.lock().unwrap().push(id);
            if input == "calls" {
                // a void call ends on its first poll
                let mut void = CallRequest::new("other::void", json!(1));
                void.action = Some(CallAction::Void);
                iii.call(void).now_or_never().unwrap().unwrap();
                let iii = iii.clone();
                let call = async move { iii.call(CallRequest::new("tp::target", json!(2))).await };
                *task.lock().unwrap() = Some(tokio::spawn(iii_sdk::scope(invocation, call)));
            }
            true
        }
    };
    let entry = RegisterFunction::new_async(move |input: Value| {
        let task = task.lock().unwrap().take();
        async move {
            let Some(task) = task else {
                return Ok(input);
            };
            task.await.expect("the predicate's task")
        }
    });
    let entry = iii.register_function("tp::entry", entry.trace_payloads_when(predicate));
    let publication_id = confirm(&mock, "tp::entry").await;

    mock.send_to_client(json!({
        "type": "invokefunction", "invocation_id": INVOCATION, "function_id": "tp::entry",
        "data": "calls", "publication_id": publication_id, "fx_context": REFERENCE
    }));
    for function_id in ["other::void", "tp::target"] {
        let call = sent_call(&mock, function_id).await;
        assert_eq!(call["fx_context"], REFERENCE, "{call}");
        assert_eq!(call["caller"]["function_id"], "tp::entry", "{call}");
        assert_eq!(call["caller"]["invocation_id"], INVOCATION, "{call}");
    }
    // The engine refuses the call: the limit holds for the predicate too.
    let call = sent_call(&mock, "tp::target").await;
    mock.send_to_client(json!({
        "type": "invocationresult", "function_id": "tp::target",
        "invocation_id": call["invocation_id"],
        "error": { "code": "FX_DENIED", "message": "not permitted" }
    }));
    let answer = answer_to(&mock, INVOCATION).await;
    assert_eq!(answer["error"]["code"], "FX_DENIED", "{answer}");

    // A local call: the scope is the one of the function, not of its caller.
    assert!(entry.local_dispatch_active());
    let caller = {
        let iii = iii.clone();
        RegisterFunction::new_async(move |input: Value| {
            let iii = iii.clone();
            async move { iii.call(CallRequest::new("tp::entry", input)).await }
        })
    };
    host(&iii, &mock, "tp::caller", caller).await;
    let called: Result<Value, Error> = iii.call(CallRequest::new("tp::caller", json!("x"))).await;
    assert_eq!(called.expect("a local call"), "x");
    let own = Some("tp::entry".to_string());
    assert_eq!(*seen.lock().unwrap(), [own.clone(), own]);
}
