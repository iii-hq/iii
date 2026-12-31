//! Runs the shared vectors in `sdk/fixtures/trace-context/`, which the Node,
//! Python, Rust and Go SDKs run: what a worker without a tracer forwards for an
//! incoming traceparent.

use std::path::Path;

use iii_helpers::observability::opentelemetry::{
    global,
    trace::{TraceContextExt, Tracer},
};
use iii_helpers::observability::{extract_context, inject_traceparent};
use serde_json::Value;

#[test]
fn forwards_the_shared_vectors_without_a_tracer() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../fixtures/trace-context/traceparent.json");
    let text = std::fs::read_to_string(&path).expect("read the shared vectors");
    let vectors: Value = serde_json::from_str(&text).expect("parse the shared vectors");
    let cases = vectors["cases"].as_array().expect("cases");
    assert!(
        cases.len() >= 10,
        "{} cases in {}",
        cases.len(),
        path.display()
    );
    // No provider is installed, so this is the no-op tracer the SDK gets.
    let tracer = global::tracer("iii-rust-sdk");
    for case in cases {
        let parent = extract_context(case["traceparent"].as_str(), None);
        let span = tracer
            .span_builder("execute")
            .start_with_context(&tracer, &parent);
        let _guard = parent.with_span(span).attach();
        assert_eq!(
            inject_traceparent().as_deref(),
            case["forward"].as_str(),
            "{}",
            case["note"]
        );
    }
}
