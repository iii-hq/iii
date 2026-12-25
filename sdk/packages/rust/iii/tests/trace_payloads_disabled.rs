//! With `III_DISABLE_TRACE_PAYLOADS` set, no function records its calls'
//! payloads, whatever its own `trace_payloads` says, and no predicate is
//! asked. A test binary of its own: it sets the variable before any thread
//! of its runtime or worker starts.

mod common;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SimpleSpanProcessor};
use serde_json::json;

use common::mock_engine::MockEngine;
use common::trace_payloads::{call_routed, echo, host, hosted_worker, payload_events};
use iii_sdk::CallRequest;

#[test]
fn the_process_switch_wins_over_every_function() {
    // SAFETY: the only test of this binary, before it builds its runtime or
    // starts a worker: no other thread of the test reads the environment.
    unsafe { std::env::set_var("III_DISABLE_TRACE_PAYLOADS", "1") };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(async {
            let exporter = InMemorySpanExporter::default();
            let provider = SdkTracerProvider::builder()
                .with_span_processor(SimpleSpanProcessor::new(exporter.clone()))
                .build();
            opentelemetry::global::set_tracer_provider(provider.clone());

            let mock = MockEngine::start().await;
            let iii = hosted_worker(&mock).await;
            host(&iii, &mock, "tp::on", echo().trace_payloads(true)).await;
            let asked = Arc::new(AtomicUsize::new(0));
            host(&iii, &mock, "tp::counted", {
                let asked = asked.clone();
                echo().trace_payloads_when(move |_| {
                    asked.fetch_add(1, Ordering::SeqCst);
                    true
                })
            })
            .await;

            call_routed(
                &mock,
                "22222222-0000-4000-8000-000000000001",
                "tp::on",
                json!({ "db": "a" }),
            )
            .await;
            call_routed(
                &mock,
                "22222222-0000-4000-8000-000000000002",
                "tp::counted",
                json!({ "db": "a" }),
            )
            .await;
            let local = iii
                .call(CallRequest::new("tp::counted", json!({ "db": "b" })))
                .await;
            assert_eq!(local.unwrap(), json!({ "db": "b" }));

            // the spans are there, without payloads; the predicate was not asked
            assert_eq!(payload_events(&exporter, "tp::on"), vec![(None, false)]);
            assert_eq!(
                payload_events(&exporter, "tp::counted"),
                vec![(None, false), (None, false)]
            );
            assert_eq!(asked.load(Ordering::SeqCst), 0);

            iii.shutdown_async().await;
            let _ = provider.shutdown();
        });
}
