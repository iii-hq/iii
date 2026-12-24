//! `engine::functions::list` over a large registry: the whole list, an answer
//! that says nothing changed, and the ids alone.
//!
//! The sizes are a budget this bench asserts on every run: an unchanged answer
//! fits in [`UNCHANGED_BYTES`], however many functions there are, and a row of
//! ids in [`ID_ROW_BYTES`]. The latencies are compared with the previous
//! release by the Benchmark Release workflow, which alerts on a slowdown.

use std::{sync::Arc, time::Duration};

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use iii::{
    engine::{Engine, EngineTrait, Handler, RegisterFunctionRequest},
    function::FunctionResult,
    workers::{
        engine_fn::EngineFunctionsWorker, observability::metrics::ensure_default_meter,
        traits::Worker,
    },
};
use serde_json::{Value, json};

const FUNCTIONS: usize = 4_000;
const UNCHANGED_BYTES: usize = 128;
const ID_ROW_BYTES: usize = 64;

fn registry() -> Arc<Engine> {
    let engine = Arc::new(Engine::new());
    let worker = EngineFunctionsWorker::new(engine.clone());
    Worker::register_functions(&worker, engine.clone());
    for n in 0..FUNCTIONS {
        engine.register_function_handler(
            RegisterFunctionRequest {
                function_id: format!("bench::function-{n}"),
                description: Some(format!("Made-up function number {n} of the benchmark.")),
                request_format: None,
                response_format: None,
                metadata: Some(json!({ "title": format!("Function {n}"), "tags": ["a", "b"] })),
            },
            Handler::new(|_input: Value| async move { FunctionResult::Success(None) }),
        );
    }
    engine
}

fn functions_list_benchmark(c: &mut Criterion) {
    ensure_default_meter();
    let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");
    let engine = {
        let _guard = rt.enter();
        registry()
    };
    let list = |input: Value| {
        let engine = engine.clone();
        async move {
            engine
                .call("engine::functions::list", input)
                .await
                .expect("the list answers")
                .expect("the list has a result")
        }
    };

    let full = rt.block_on(list(json!({})));
    let rows = full["functions"].as_array().expect("rows").len();
    assert!(rows >= FUNCTIONS, "{rows} rows");
    let known = json!({ "known_version": full["version"] });
    let unchanged = rt.block_on(list(known.clone())).to_string().len();
    assert!(unchanged <= UNCHANGED_BYTES, "unchanged: {unchanged} bytes");
    let ids = rt.block_on(list(json!({ "fields": [] }))).to_string().len();
    assert!(
        ids <= UNCHANGED_BYTES + rows * ID_ROW_BYTES,
        "ids: {ids} bytes"
    );

    let mut group = c.benchmark_group("functions_list");
    group.sample_size(20);
    group.measurement_time(Duration::from_secs(5));
    for (name, input) in [
        ("full", json!({})),
        ("unchanged", known),
        ("ids", json!({ "fields": [] })),
    ] {
        group.bench_with_input(BenchmarkId::new(name, rows), &input, |b, input| {
            b.to_async(&rt).iter(|| list(input.clone()));
        });
    }
    group.finish();
}

criterion_group!(benches, functions_list_benchmark);
criterion_main!(benches);
