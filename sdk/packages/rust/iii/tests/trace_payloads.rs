//! A function's `trace_payloads` keeps its calls' input and output off their
//! `execute` spans: all of them (`trace_payloads(false)`), or those its
//! predicate turns down (`trace_payloads_when`), for calls routed by the
//! engine and local calls alike. A test binary of its own, since it installs
//! a recording tracer provider for the whole process.

mod common;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use opentelemetry::trace::Status;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SimpleSpanProcessor};
use serde_json::{Value, json};

use common::mock_engine::MockEngine;
use common::trace_payloads::{
    WAIT, answer_to, call_routed, call_routed_in, confirm, echo, host, host_with, hosted_worker,
    payload_events,
};
use iii_helpers::http::{HttpInvocationConfig, HttpMethod};
use iii_sdk::{CallRequest, Error, RegisterFunction};

/// `#[iii_sdk::function]` takes the same two options.
#[iii_sdk::function(function_id = "tp::defined-off", trace_payloads = false)]
fn defined_off(input: Value) -> Result<Value, Error> {
    Ok(input)
}

#[iii_sdk::function(
    function_id = "tp::defined-when",
    trace_payloads_when = |input| input["db"] == "public"
)]
async fn defined_when(input: Value) -> Result<Value, Error> {
    Ok(input)
}

#[allow(deprecated)] // HTTP functions still take the options.
fn http() -> RegisterFunction {
    RegisterFunction::http(HttpInvocationConfig {
        url: "https://example.com/invoke".into(),
        method: HttpMethod::Post,
        timeout_ms: None,
        headers: Default::default(),
        auth: None,
    })
}

#[tokio::test]
async fn a_function_keeps_its_calls_payloads_out_of_the_traces() {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_span_processor(SimpleSpanProcessor::new(exporter.clone()))
        .build();
    opentelemetry::global::set_tracer_provider(provider.clone());
    // SAFETY: the only test of this binary, before it starts a worker.
    unsafe { std::env::remove_var("III_DISABLE_TRACE_PAYLOADS") };

    let mock = MockEngine::start().await;
    let iii = hosted_worker(&mock).await;
    host(&iii, &mock, "tp::default", echo()).await;
    host(
        &iii,
        &mock,
        "tp::off",
        RegisterFunction::new_async(|input: Value| async move { Ok::<_, Error>(input) })
            .trace_payloads(false),
    )
    .await;
    host(&iii, &mock, "tp::on", echo().trace_payloads(true)).await;
    host(
        &iii,
        &mock,
        "tp::when",
        echo().trace_payloads_when(|input| input["db"] == "public"),
    )
    .await;
    host(
        &iii,
        &mock,
        "tp::panics",
        echo().trace_payloads_when(|_| panic!("a predicate that panics")),
    )
    .await;

    host(
        &iii,
        &mock,
        "tp::off-fails",
        RegisterFunction::new(|_: Value| Err::<Value, _>(Error::Handler("boom".into())))
            .trace_payloads(false),
    )
    .await;
    // answers what the predicate admits, whatever it is asked: the decision
    // is the input's
    host(
        &iii,
        &mock,
        "tp::when-input",
        RegisterFunction::new(|_: Value| Ok::<_, Error>(json!({ "db": "public" })))
            .trace_payloads_when(|input| input["db"] == "public"),
    )
    .await;
    let asked = Arc::new(AtomicUsize::new(0));
    host(&iii, &mock, "tp::counted", {
        let asked = asked.clone();
        echo().trace_payloads_when(move |_| {
            asked.fetch_add(1, Ordering::SeqCst);
            true
        })
    })
    .await;

    // observed: local calls go through iii's delivery
    let observer = || {
        json!([{ "id": "o", "args": {}, "filters": {}, "target": "t::o",
                 "capture": ["input", "output"] }])
    };
    host_with(&iii, &mock, "tp::observed", echo(), observer()).await;
    host_with(
        &iii,
        &mock,
        "tp::observed-off",
        echo().trace_payloads(false),
        observer(),
    )
    .await;
    host_with(
        &iii,
        &mock,
        "tp::observed-when",
        echo().trace_payloads_when(|input| input["db"] == "public"),
        observer(),
    )
    .await;

    // routed by the engine
    call_routed(
        &mock,
        "11111111-0000-4000-8000-000000000001",
        "tp::default",
        json!({ "db": "a" }),
    )
    .await;
    call_routed(
        &mock,
        "11111111-0000-4000-8000-000000000002",
        "tp::off",
        json!({ "db": "a" }),
    )
    .await;
    call_routed(
        &mock,
        "11111111-0000-4000-8000-000000000003",
        "tp::on",
        json!({ "db": "a" }),
    )
    .await;
    call_routed(
        &mock,
        "11111111-0000-4000-8000-000000000004",
        "tp::when",
        json!({ "db": "public" }),
    )
    .await;
    call_routed(
        &mock,
        "11111111-0000-4000-8000-000000000005",
        "tp::when",
        json!({ "db": "private" }),
    )
    .await;
    call_routed(
        &mock,
        "11111111-0000-4000-8000-000000000006",
        "tp::panics",
        json!({ "db": "a" }),
    )
    .await;
    call_routed(
        &mock,
        "11111111-0000-4000-8000-000000000007",
        "tp::off-fails",
        json!({ "db": "a" }),
    )
    .await;
    call_routed(
        &mock,
        "11111111-0000-4000-8000-00000000000a",
        "tp::when-input",
        json!({ "db": "private" }),
    )
    .await;
    // defined with the attribute
    for (n, db) in ["public", "private"].into_iter().enumerate() {
        for (group, id) in ["tp::defined-off", "tp::defined-when"].iter().enumerate() {
            let invocation = format!("22222222-0000-4000-8000-0000000000{group}{n}");
            let reply = call_routed(&mock, &invocation, id, json!({ "db": db })).await;
            assert_eq!(reply["result"], json!({ "db": db }), "{reply}");
        }
    }
    // and called locally: no call of them goes to the engine
    for id in ["tp::defined-off", "tp::defined-when"] {
        confirm(&mock, id).await;
    }
    mock.send_to_client(json!({ "type": "ping" }));
    mock.wait_for(|m| m.iter().any(|f| f["type"] == "pong"), WAIT)
        .await;
    for db in ["public", "private"] {
        for id in ["tp::defined-off", "tp::defined-when"] {
            let request = CallRequest::new(id, json!({ "db": db }));
            assert_eq!(iii.call(request).await.unwrap(), json!({ "db": db }));
        }
    }
    let sent = mock.received_messages();
    let routed = |f: &&Value| {
        f["type"] == "invokefunction"
            && f["function_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("tp::"))
    };
    assert_eq!(sent.iter().find(routed), None);
    // a marked request schema: its calls carry the engine's evidence, and are never local
    let marked = iii.register_function(
        "tp::marked",
        echo()
            .request_format(json!({
                "type": "object",
                "properties": { "done": { "type": "string", "x-iii-function-ref": true } }
            }))
            .trace_payloads_when(|input| input["db"] == "public"),
    );
    let publication_id = confirm(&mock, "tp::marked").await;
    for (n, db) in ["public", "private"].into_iter().enumerate() {
        let invocation = format!("33333333-0000-4000-8000-00000000000{n}");
        mock.send_to_client(json!({
            "type": "invokefunction", "invocation_id": invocation, "function_id": "tp::marked",
            "data": { "db": db }, "publication_id": publication_id,
            "fx_context": "44444444-0000-4000-8000-000000000000"
        }));
        let reply = answer_to(&mock, &invocation).await;
        assert_eq!(reply["result"], json!({ "db": db }), "{reply}");
    }
    assert!(!marked.local_dispatch_active());
    // a caller's trace that is not sampled: the span does not record, so the
    // predicate is not asked; the call itself runs
    let reply = call_routed_in(
        &mock,
        "11111111-0000-4000-8000-000000000008",
        "tp::counted",
        json!({ "db": "a" }),
        Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00"),
    )
    .await;
    assert_eq!(reply["result"], json!({ "db": "a" }), "{reply}");
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    call_routed(
        &mock,
        "11111111-0000-4000-8000-000000000009",
        "tp::counted",
        json!({ "db": "a" }),
    )
    .await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    // local calls
    let local = |id: &str, data: Value| iii.call(CallRequest::new(id, data));
    for id in ["tp::default", "tp::on"] {
        assert_eq!(
            local(id, json!({ "db": "a" })).await.unwrap(),
            json!({ "db": "a" })
        );
    }
    assert_eq!(
        local("tp::off", json!({ "db": "b" })).await.unwrap(),
        json!({ "db": "b" })
    );
    assert_eq!(
        local("tp::when", json!({ "db": "private" })).await.unwrap(),
        json!({ "db": "private" })
    );
    assert_eq!(
        local("tp::when", json!({ "db": "public" })).await.unwrap(),
        json!({ "db": "public" })
    );
    for (id, db) in [
        ("tp::observed", "d"),
        ("tp::observed-off", "d"),
        ("tp::observed-when", "public"),
        ("tp::observed-when", "private"),
    ] {
        assert_eq!(
            local(id, json!({ "db": db })).await.unwrap(),
            json!({ "db": db })
        );
    }
    // what an observer captures is not the function's to keep: its report
    // carries the input, `trace_payloads(false)` or not
    let observed_input = |frames: &[Value], id: &str| {
        frames
            .iter()
            .filter(|f| f["type"] == "invocationsobserved")
            .flat_map(|f| f["items"].as_array().cloned().unwrap_or_default())
            .find(|item| item["function_id"] == id)
            .map(|item| item["input"].clone())
    };
    let frames = mock
        .wait_for(
            |m| observed_input(m, "tp::observed-off").is_some(),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        observed_input(&frames, "tp::observed-off"),
        Some(json!({ "db": "d" })),
        "{frames:#?}"
    );
    // the predicate's panic left the call alone
    assert_eq!(
        local("tp::panics", json!({ "db": "c" })).await.unwrap(),
        json!({ "db": "c" })
    );

    // an HTTP function runs no handler here: the options have no effect on
    // it, and the engine gets nothing of them
    let mut registered = Vec::new();
    for (id, registration) in [
        ("tp::http", http()),
        ("tp::http-off", http().trace_payloads(false)),
        ("tp::http-when", http().trace_payloads_when(|_| true)),
    ] {
        iii.register_function(id, registration);
        confirm(&mock, id).await;
        let is_it = |f: &&Value| f["type"] == "registerfunction" && f["id"] == id;
        let mut frame = mock.received_messages().iter().find(is_it).unwrap().clone();
        frame["id"] = Value::Null;
        frame["publication_id"] = Value::Null;
        registered.push(frame);
    }
    assert_eq!(registered[1], registered[0]);
    assert_eq!(registered[2], registered[0]);
    let invocation = "11111111-0000-4000-8000-00000000000b";
    let reply = call_routed(&mock, invocation, "tp::http-when", json!({})).await;
    assert_eq!(reply["error"]["code"], "function_not_invokable", "{reply}");
    assert_eq!(payload_events(&exporter, "tp::http-when"), vec![]);

    // default and `true`: input and output recorded, routed or local
    for function in ["tp::default", "tp::on"] {
        let events = payload_events(&exporter, function);
        assert_eq!(events.len(), 2, "{function}: {events:?}");
        for (input, output) in &events {
            assert!(
                input.as_deref().is_some_and(|json| json.contains("\"a\"")),
                "{function}: {events:?}"
            );
            assert!(output, "{function}: {events:?}");
        }
    }
    // observed: recorded by default, kept out as the function says
    let events = payload_events(&exporter, "tp::observed");
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].0.is_some() && events[0].1, "{events:?}");
    let events = payload_events(&exporter, "tp::observed-off");
    assert_eq!(events, vec![(None, false)]);
    let events = payload_events(&exporter, "tp::observed-when");
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(
        events.iter().filter(|(input, _)| input.is_some()).count(),
        1,
        "{events:?}"
    );
    assert!(
        events.iter().all(|(input, output)| input
            .as_ref()
            .map_or(!output, |json| json.contains("public") && *output)),
        "{events:?}"
    );
    // `false`: neither, routed or local
    let events = payload_events(&exporter, "tp::off");
    assert_eq!(events, vec![(None, false), (None, false)]);
    // a panicking predicate: neither
    let events = payload_events(&exporter, "tp::panics");
    assert_eq!(events, vec![(None, false), (None, false)]);
    // the predicate: only the calls it admits, by their input
    let events = payload_events(&exporter, "tp::when");
    assert_eq!(events.len(), 4, "{events:?}");
    let recorded: Vec<&String> = events
        .iter()
        .filter_map(|(input, _)| input.as_ref())
        .collect();
    assert_eq!(recorded.len(), 2, "{events:?}");
    assert!(
        recorded.iter().all(|json| json.contains("public")),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .all(|(input, output)| input.is_some() == *output),
        "the output follows the input's decision: {events:?}"
    );

    // a failed call without payloads: its status and `exception` event stay
    let spans = exporter.get_finished_spans().expect("the exporter");
    let failed: Vec<_> = spans
        .iter()
        .filter(|span| span.name == "execute tp::off-fails")
        .collect();
    assert_eq!(failed.len(), 1);
    let names: Vec<&str> = failed[0].events.iter().map(|e| e.name.as_ref()).collect();
    assert!(names.contains(&"exception"), "{names:?}");
    assert!(
        !names.iter().any(|name| name.starts_with("iii.invocation.")),
        "{names:?}"
    );
    assert!(matches!(failed[0].status, Status::Error { .. }));
    // the sampled call of the counted function only
    let events = payload_events(&exporter, "tp::counted");
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].0.is_some() && events[0].1, "{events:?}");

    // decided by the input, not by the output
    let events = payload_events(&exporter, "tp::when-input");
    assert_eq!(events, vec![(None, false)]);

    // the attribute's options (routed, then local), and those of a function with a marked schema
    let events = payload_events(&exporter, "tp::defined-off");
    assert_eq!(events, vec![(None, false); 4]);
    for (function, calls) in [("tp::defined-when", 4), ("tp::marked", 2)] {
        let events = payload_events(&exporter, function);
        assert_eq!(events.len(), calls, "{function}: {events:?}");
        for pair in events.chunks(2) {
            let recorded = pair[0].0.as_deref();
            assert!(
                recorded.is_some_and(|json| json.contains("public")) && pair[0].1,
                "{function}: {events:?}"
            );
            assert_eq!(pair[1], (None, false), "{function}");
        }
    }

    iii.shutdown_async().await;
    let _ = provider.shutdown();
}
