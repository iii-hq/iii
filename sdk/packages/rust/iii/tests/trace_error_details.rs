//! `trace_error_details(false)` keeps the error text of a function's failed
//! calls out of their `execute` spans and of the SDK's log, for calls routed
//! by the engine and local calls alike; the caller still gets the whole
//! error. A test binary of its own, since it installs a recording tracer
//! provider and a log subscriber for the whole process.

mod common;

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use opentelemetry::trace::Status;
use opentelemetry_sdk::trace::{
    InMemorySpanExporter, SdkTracerProvider, SimpleSpanProcessor, SpanData,
};
use serde_json::{Value, json};

use common::mock_engine::MockEngine;
use common::trace_payloads::{WAIT, call_routed, confirm, host, host_with, hosted_worker};
use iii_sdk::{CallAction, CallRequest, Error, RegisterFunction};

/// What only the errors of the handlers say.
const SECRET: &str = "hunter2";

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Typed {
    #[allow(dead_code)]
    n: u32,
}

/// The fields of every event the SDK logs, one line per event.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    /// The lines about calls nobody waits for.
    fn failures(&self) -> Vec<String> {
        let lines = self.0.lock().unwrap();
        lines
            .iter()
            .filter(|line| line.contains("error handling async invocation"))
            .cloned()
            .collect()
    }
}

impl tracing::Subscriber for Log {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("iii_sdk")
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Line(String);
        impl tracing::field::Visit for Line {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
                self.0.push_str(&format!("{}={value:?} ", field.name()));
            }
        }
        let mut line = Line(String::new());
        event.record(&mut line);
        self.0.lock().unwrap().push(line.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Its client registers it, with the option.
#[iii_sdk::function(function_id = "ted::off-macro", trace_error_details = false)]
fn defined(_input: Value) -> Result<Value, Error> {
    Err(Error::Handler(format!("bad {SECRET}")))
}

fn fails() -> RegisterFunction {
    RegisterFunction::new(|_: Value| Err::<Value, _>(Error::Handler(format!("bad {SECRET}"))))
}

fn fails_with_a_code() -> RegisterFunction {
    RegisterFunction::new(|_: Value| {
        Err::<Value, _>(Error::Remote {
            code: "BAD_INPUT".into(),
            message: format!("bad {SECRET}"),
            stacktrace: Some(format!("at {SECRET}")),
            details: json!({ "input": SECRET })
                .as_object()
                .cloned()
                .map(Box::new),
        })
    })
}

/// The attributes of the span's `exception` event.
fn exception(span: &SpanData) -> Vec<(String, String)> {
    let events: Vec<_> = span
        .events
        .iter()
        .filter(|event| event.name == "exception")
        .collect();
    assert_eq!(events.len(), 1, "{span:?}");
    events[0]
        .attributes
        .iter()
        .map(|kv| (kv.key.to_string(), kv.value.to_string()))
        .collect()
}

#[tokio::test]
async fn a_function_keeps_its_errors_out_of_the_traces() {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_span_processor(SimpleSpanProcessor::new(exporter.clone()))
        .build();
    opentelemetry::global::set_tracer_provider(provider.clone());
    let log = Log::default();
    tracing::subscriber::set_global_default(log.clone()).expect("no other subscriber");
    // SAFETY: the only test of this binary, before it starts a worker.
    unsafe { std::env::remove_var("III_DISABLE_TRACE_PAYLOADS") };

    let mock = MockEngine::start().await;
    let iii = hosted_worker(&mock).await;
    let off = |registration: RegisterFunction| registration.trace_error_details(false);
    host(&iii, &mock, "ted::default", fails()).await;
    host(&iii, &mock, "ted::on", fails().trace_error_details(true)).await;
    host(&iii, &mock, "ted::off", off(fails())).await;
    host(&iii, &mock, "ted::off-code", off(fails_with_a_code())).await;
    let aborted = RegisterFunction::new(|_: Value| {
        Err::<Value, _>(Error::StreamAborted {
            reason: format!("bad {SECRET}"),
        })
    });
    host(&iii, &mock, "ted::off-stream", off(aborted)).await;
    // the deserialization error quotes the input, which `trace_payloads`
    // keeps off the span: a routed call's input is read by the handler alone
    let typed = RegisterFunction::new(|_: Typed| Ok::<_, Error>(json!({})));
    host(
        &iii,
        &mock,
        "ted::off-typed",
        off(typed).trace_payloads(false),
    )
    .await;
    let panics =
        RegisterFunction::new(|_: Value| -> Result<Value, Error> { panic!("bad {SECRET}") });
    host(&iii, &mock, "ted::off-panics", off(panics)).await;
    let succeeds = RegisterFunction::new(|input: Value| Ok::<_, Error>(input));
    host(&iii, &mock, "ted::off-ok", off(succeeds)).await;
    confirm(&mock, "ted::off-macro").await;
    // observed: its local calls are run by the delivery's own path
    let observers = json!([{ "id": "o", "args": {}, "filters": {}, "target": "t::o",
                             "capture": ["error"] }]);
    host_with(&iii, &mock, "ted::off-observed", off(fails()), observers).await;

    // the option stays on the worker
    let frames = mock.wait_for(|_| true, WAIT).await;
    let registration = frames
        .iter()
        .find(|f| f["type"] == "registerfunction" && f["id"] == "ted::off")
        .expect("registered");
    let keys = registration.as_object().expect("an object").keys();
    assert!(
        keys.clone().all(|key| !key.contains("trace")),
        "{registration}"
    );

    // the caller gets the whole error, routed or local
    let functions = [
        ("ted::default", "invocation_failed", "InvocationError"),
        ("ted::on", "invocation_failed", "InvocationError"),
        ("ted::off", "invocation_failed", "InvocationError"),
        ("ted::off-code", "BAD_INPUT", "BAD_INPUT"),
        ("ted::off-stream", "STREAM_ABORTED", "STREAM_ABORTED"),
        ("ted::off-typed", "invocation_failed", "InvocationError"),
        ("ted::off-panics", "invocation_failed", "InvocationError"),
        ("ted::off-macro", "invocation_failed", "InvocationError"),
        ("ted::off-observed", "invocation_failed", "InvocationError"),
    ];
    for (n, (id, code, _)) in functions.iter().enumerate() {
        let input = if *id == "ted::off-typed" {
            json!({ "n": SECRET })
        } else {
            json!({ "db": "a" })
        };
        let invocation_id = format!("22222222-0000-4000-8000-{n:012}");
        let answer = call_routed(&mock, &invocation_id, id, input.clone()).await;
        assert_eq!(answer["error"]["code"], *code, "{answer}");
        assert!(
            answer["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(SECRET)),
            "{answer}"
        );
        if *code == "BAD_INPUT" {
            assert_eq!(answer["error"]["details"]["input"], SECRET, "{answer}");
        }
        let error = iii.call(CallRequest::new(*id, input)).await.unwrap_err();
        let error = error.invocation_error().expect("the handler's error");
        assert_eq!(error.code, *code);
        assert!(error.message.contains(SECRET), "{error:?}");
    }

    let spans_of = |id: &str| -> Vec<SpanData> {
        let name = format!("execute {id}");
        let mut spans = exporter.get_finished_spans().expect("the exporter");
        spans.retain(|span| span.name == name);
        spans
    };
    for (id, _, exception_type) in functions {
        let spans = spans_of(id);
        assert_eq!(spans.len(), 2, "{id}: a routed and a local call");
        for span in &spans {
            let exception = exception(span);
            assert_eq!(
                exception[0],
                ("exception.type".into(), exception_type.into())
            );
            let output = span
                .events
                .iter()
                .find(|event| event.name == "iii.invocation.output");
            if id == "ted::default" || id == "ted::on" {
                let Status::Error { description } = &span.status else {
                    panic!("{id}: {:?}", span.status)
                };
                assert!(description.contains(SECRET), "{description}");
                assert_eq!(exception[1].0, "exception.message");
                assert!(exception[1].1.contains(SECRET), "{exception:?}");
                assert_eq!(exception[2].0, "exception.stacktrace");
                assert!(format!("{output:?}").contains(SECRET), "{output:?}");
                continue;
            }
            assert_eq!(span.status, Status::error(""), "{id}");
            assert_eq!(exception.len(), 1, "{id}: {exception:?}");
            assert!(!format!("{span:?}").contains(SECRET), "{id}: {span:?}");
            // the payloads stay `trace_payloads`' to decide
            assert_eq!(output.is_some(), id != "ted::off-typed", "{id}");
        }
    }

    // the shared vectors every SDK runs (`sdk/fixtures/trace`)
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/trace/error-details.json");
    let text = std::fs::read_to_string(&path).expect("read the shared vectors");
    let vectors: Value = serde_json::from_str(&text).expect("parse the shared vectors");
    let cases = vectors["cases"].as_array().expect("cases");
    assert!(cases.len() >= 3, "{} cases", cases.len());
    for (n, case) in cases.iter().enumerate() {
        let (note, expect) = (&case["note"], &case["expect"]);
        let id = format!("ted::vector-{n}");
        let error = case["error"].clone();
        let coded = RegisterFunction::new(move |_: Value| {
            Err::<Value, _>(Error::Remote {
                code: error["code"].as_str().expect("a code").into(),
                message: error["message"].as_str().expect("a message").into(),
                stacktrace: None,
                details: None,
            })
        });
        host(&iii, &mock, &id, off(coded)).await;
        let invocation_id = format!("33333333-0000-4000-8000-{n:012}");
        let answer = call_routed(&mock, &invocation_id, &id, json!({})).await;
        let answer =
            json!({ "code": answer["error"]["code"], "message": answer["error"]["message"] });
        assert_eq!(answer, expect["caller"], "{note}");
        let error = iii.call(CallRequest::new(&id, json!({}))).await;
        let error = error.unwrap_err().invocation_error().expect("the error");
        let error = json!({ "code": error.code, "message": error.message });
        assert_eq!(error, expect["caller"], "{note}");

        let spans = spans_of(&id);
        assert_eq!(spans.len(), 2, "{note}");
        for span in &spans {
            let (failed, description) = match &span.status {
                Status::Error { description } => (true, description.as_ref()),
                _ => (false, ""),
            };
            let status = json!({ "error": failed, "description": description });
            assert_eq!(status, expect["status"], "{note}");
            let recorded: serde_json::Map<String, Value> = exception(span)
                .into_iter()
                .map(|(key, value)| (key, value.into()))
                .collect();
            assert_eq!(Value::Object(recorded), expect["exception"], "{note}");
            let output = span
                .events
                .iter()
                .find(|event| event.name == "iii.invocation.output")
                .expect("an output event");
            let field = |key: &str| -> Value {
                let kv = output.attributes.iter().find(|kv| kv.key.as_str() == key);
                serde_json::from_str(&kv.expect(key).value.to_string()).expect("JSON")
            };
            let output =
                json!({ "json": field("iii.payload.json"), "ok": field("iii.payload.ok") });
            assert_eq!(output, expect["output"], "{note}");
        }
    }

    // a call that succeeds is recorded as ever
    let input = json!({ "db": "a" });
    let output = iii
        .call(CallRequest::new("ted::off-ok", input.clone()))
        .await
        .expect("succeeds");
    assert_eq!(output, input);
    let spans = spans_of("ted::off-ok");
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].status, Status::Ok);
    let output = spans[0]
        .events
        .iter()
        .find(|event| event.name == "iii.invocation.output");
    assert!(format!("{output:?}").contains("db"), "{output:?}");

    // a call nobody waits for: its failure is logged, routed or local
    assert!(log.failures().is_empty());
    for (id, quoted) in [("ted::default", true), ("ted::off", false)] {
        let before = log.failures().len();
        mock.send_to_client(json!({
            "type": "invokefunction", "function_id": id, "data": {}
        }));
        let mut void = CallRequest::new(id, json!({}));
        void.action = Some(CallAction::Void);
        iii.call(void).await.expect("sent");
        let deadline = tokio::time::Instant::now() + WAIT;
        while log.failures().len() < before + 2 {
            assert!(tokio::time::Instant::now() < deadline, "{id} never logged");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        for line in &log.failures()[before..] {
            assert_eq!(line.contains(SECRET), quoted, "{line}");
            assert!(line.contains("invocation_failed"), "{line}");
        }
    }

    iii.shutdown_async().await;
    let _ = provider.shutdown();
}
