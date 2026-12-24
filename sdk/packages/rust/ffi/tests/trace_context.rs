//! The trace context of the calls Swift and Kotlin make, asserted on the
//! frames the worker puts on a loopback socket. The test polls the calls on
//! its own runtime, where the handler's OpenTelemetry context is absent, as
//! it is on Swift's and Kotlin's threads.

#[path = "../../iii/tests/common/mock_engine.rs"]
mod mock_engine;

use std::sync::Arc;
use std::time::Duration;

use iii_ffi::{
    CallOptions, FunctionHandler, FunctionOptions, IiiError, Invocation, Worker, WorkerOptions,
};
use iii_helpers::observability::{extract_context, opentelemetry::trace::FutureExt as _};
use mock_engine::MockEngine;
use serde_json::{Value, json};
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(5);
const FIRST: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const SECOND: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00";

/// Hands each invocation to the test, which calls from outside the handler.
struct HandOff(mpsc::UnboundedSender<Arc<Invocation>>);

#[async_trait::async_trait]
impl FunctionHandler for HandOff {
    async fn handle(&self, invocation: Arc<Invocation>) -> Result<String, IiiError> {
        self.0.send(invocation).unwrap();
        Ok("null".into())
    }
}

async fn frame(mock: &MockEngine, pred: impl Fn(&Value) -> bool) -> Value {
    let frames = mock.wait_for(|m| m.iter().any(&pred), WAIT).await;
    let found = frames.iter().find(|m| pred(m)).cloned();
    found.unwrap_or_else(|| panic!("no matching frame in {frames:#?}"))
}

/// The call of `function_id` the worker sent.
async fn sent(mock: &MockEngine, function_id: &str) -> Value {
    frame(mock, |m| {
        m["type"] == "invokefunction" && m["function_id"] == function_id
    })
    .await
}

async fn connect(mock: &MockEngine) -> Arc<Worker> {
    let worker = Worker::connect(mock.url().into(), WorkerOptions::default()).unwrap();
    sent(mock, "engine::workers::register").await;
    mock.send_to_client(json!({
        "type": "workerregistered", "worker_id": "w-1", "reattach_token": "t",
        "features": ["observe.v1", "observe.v2", "observe.capture", "local-dispatch.v1"],
    }));
    worker
        .wait_until_registered(WAIT.as_millis() as u64)
        .await
        .unwrap();
    worker
}

fn answer(mock: &MockEngine, call: &Value) {
    mock.send_to_client(json!({
        "type": "invocationresult", "invocation_id": call["invocation_id"],
        "function_id": call["function_id"], "result": call["function_id"],
    }));
}

fn parent(traceparent: &str) -> CallOptions {
    CallOptions {
        traceparent: Some(traceparent.into()),
        ..CallOptions::default()
    }
}

fn trace_id(frame: &Value) -> &str {
    let traceparent = frame["traceparent"].as_str().expect("a traceparent");
    traceparent.split('-').nth(1).unwrap()
}

#[tokio::test]
async fn each_app_call_carries_its_own_parent() {
    let mock = MockEngine::start().await;
    let worker = connect(&mock).await;
    let call = |id: &str, options| worker.call(id.into(), "{}".into(), options);

    let engine = async {
        // All three are in flight before any is answered, last first.
        let first = sent(&mock, "app::first").await;
        let second = sent(&mock, "app::second").await;
        let none = sent(&mock, "app::none").await;
        for frame in [&none, &second, &first] {
            answer(&mock, frame);
        }
        assert_eq!(first["traceparent"], FIRST);
        assert_eq!(second["traceparent"], SECOND);
        assert_eq!(none.get("traceparent"), None);
    };
    let (first, second, none, ()) = tokio::join!(
        call("app::first", parent(FIRST)),
        call("app::second", parent(SECOND)),
        call("app::none", CallOptions::default()),
        engine,
    );
    assert_eq!(first.unwrap(), r#""app::first""#);
    assert_eq!(second.unwrap(), r#""app::second""#);
    assert_eq!(none.unwrap(), r#""app::none""#);

    worker
        .call_void("app::void".into(), "{}".into(), parent(FIRST))
        .await
        .unwrap();
    assert_eq!(sent(&mock, "app::void").await["traceparent"], FIRST);

    let engine = async {
        let enqueued = sent(&mock, "app::enqueue").await;
        answer(&mock, &enqueued);
        assert_eq!(enqueued["traceparent"], SECOND);
    };
    let (receipt, ()) = tokio::join!(
        worker.enqueue(
            "app::enqueue".into(),
            "{}".into(),
            "jobs".into(),
            parent(SECOND)
        ),
        engine
    );
    receipt.unwrap();
    worker.shutdown().await;
}

#[tokio::test]
async fn a_call_takes_no_parent_from_the_polling_thread() {
    let mock = MockEngine::start().await;
    let worker = connect(&mock).await;
    worker
        .call_void("app::none".into(), "{}".into(), CallOptions::default())
        .with_context(extract_context(Some(FIRST), Some("tenant=other")))
        .await
        .unwrap();
    let call = sent(&mock, "app::none").await;
    assert_eq!(call.get("traceparent"), None);
    assert_eq!(call.get("baggage"), None);
    worker.shutdown().await;
}

#[tokio::test]
async fn an_invalid_parent_is_refused_before_the_call_is_sent() {
    let mock = MockEngine::start().await;
    let worker = connect(&mock).await;
    for invalid in [
        "",
        "not a traceparent",
        "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
        "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
        "00-42-1-1",
        "00-+bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        "00-4BF92F3577B34DA6A3CE929D0E0E4736-00F067AA0BA902B7-01",
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-",
        "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
    ] {
        // The polling thread's valid trace does not stand in for it.
        let refused = worker
            .call_void("app::invalid".into(), "{}".into(), parent(invalid))
            .with_context(extract_context(Some(FIRST), None))
            .await;
        assert!(
            matches!(&refused, Err(IiiError::Other { detail }) if detail.contains("traceparent")),
            "{invalid:?}: {refused:?}"
        );
    }
    // Frames keep their order: a refused call would be here before this one.
    worker
        .call_void("app::valid".into(), "{}".into(), parent(FIRST))
        .await
        .unwrap();
    sent(&mock, "app::valid").await;
    let frames = mock.received_messages();
    assert!(frames.iter().all(|m| m["function_id"] != "app::invalid"));
    worker.shutdown().await;
}

#[tokio::test]
async fn a_call_within_an_invocation_joins_its_trace() {
    let mock = MockEngine::start().await;
    let worker = connect(&mock).await;
    let (tx, mut invocations) = mpsc::unbounded_channel();
    let _registration = worker
        .register_function(
            "app::handler".into(),
            FunctionOptions::default(),
            Arc::new(HandOff(tx)),
        )
        .unwrap();
    frame(&mock, |m| m["type"] == "registerfunction").await;

    // Both invocations have arrived before either makes its calls.
    let mut open = Vec::new();
    for (n, traceparent) in [(1, FIRST), (2, SECOND)] {
        mock.send_to_client(json!({
            "type": "invokefunction", "function_id": "app::handler", "data": n,
            "invocation_id": format!("5e7a9c1b-2d4f-4b6a-8c0e-1f3a5c7e9b2{n}"),
            "traceparent": traceparent, "baggage": format!("tenant=t{n}"), "observe_depth": n,
        }));
        let invocation = tokio::time::timeout(WAIT, invocations.recv()).await;
        open.push((n, traceparent, invocation.unwrap().unwrap()));
    }
    for (n, incoming, invocation) in open.into_iter().rev() {
        let within = |traceparent: Option<&str>| CallOptions {
            within: Some(invocation.clone()),
            traceparent: traceparent.map(Into::into),
            ..CallOptions::default()
        };
        let id = |form: &str| format!("app::{form}-{n}");

        let (void, own, detached) = (id("void"), id("own"), id("detached"));
        for (id, options) in [
            (&void, within(None)),
            (
                &own,
                within(Some(
                    "00-11111111111111111111111111111111-2222222222222222-01",
                )),
            ),
            (&detached, CallOptions::default()),
        ] {
            worker
                .call_void(id.clone(), "{}".into(), options)
                .await
                .unwrap();
        }
        let engine = async {
            let call = sent(&mock, &id("call")).await;
            answer(&mock, &call);
            let enqueued = sent(&mock, &id("enqueue")).await;
            answer(&mock, &enqueued);
            [call, enqueued]
        };
        let calls = async {
            worker
                .call(id("call"), "{}".into(), within(None))
                .await
                .unwrap();
            worker
                .enqueue(id("enqueue"), "{}".into(), "jobs".into(), within(None))
                .await
                .unwrap();
        };
        let ([call, enqueued], ()) = tokio::join!(engine, calls);

        let trace = incoming.split('-').nth(1).unwrap();
        for frame in [&sent(&mock, &void).await, &call, &enqueued] {
            assert_eq!(trace_id(frame), trace);
            assert_eq!(frame["traceparent"], json!(invocation.traceparent()));
            assert_eq!(frame["baggage"], format!("tenant=t{n}"));
            assert_eq!(frame["caller"]["function_id"], "app::handler");
            assert_eq!(frame["observe_depth"], n);
        }
        // Its own parent wins, and the call still names its caller.
        let own = sent(&mock, &own).await;
        assert_eq!(trace_id(&own), "1".repeat(32));
        assert_eq!(own["caller"]["function_id"], "app::handler");
        assert_eq!(own["baggage"], format!("tenant=t{n}"));
        assert_eq!(sent(&mock, &detached).await.get("traceparent"), None);
    }
    worker.shutdown().await;
}
