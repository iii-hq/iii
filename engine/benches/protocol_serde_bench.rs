mod common;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use iii::protocol::{ErrorBody, Message};
use serde_json::json;
use uuid::Uuid;

fn build_messages() -> Vec<(&'static str, Message)> {
    let invocation_id = Uuid::new_v4();

    vec![
        ("Ping", Message::Ping),
        ("Pong", Message::Pong),
        (
            "RegisterFunction",
            Message::RegisterFunction {
                publication_id: None,
                id: "bench.echo".to_string(),
                description: Some("benchmark echo handler".to_string()),
                request_format: None,
                response_format: None,
                metadata: Some(json!({"version": "1.0"})),
                invocation: None,
                args_format: None,
                private: false,
                observable: true,
                observe: None,
                bound: None,
                effects: None,
            },
        ),
        (
            "InvokeFunction",
            Message::InvokeFunction {
                publication_id: None,
                fx_context: None,
                invocation_id: Some(invocation_id),
                function_id: "bench.echo".to_string(),
                data: common::benchmark_payload(),
                traceparent: Some(
                    "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_string(),
                ),
                baggage: Some("userId=alice".to_string()),
                action: None,
                metadata: None,
                namespace: None,
                caller: None,
                observe_depth: None,
                activation: None,
            },
        ),
        (
            "InvocationResult",
            Message::InvocationResult {
                invocation_id,
                function_id: "bench.echo".to_string(),
                result: Some(json!({"status_code": 200, "body": common::benchmark_payload()})),
                error: None,
                traceparent: Some(
                    "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_string(),
                ),
                baggage: None,
                matched: None,
                delivered: false,
            },
        ),
        (
            "InvocationResult_Error",
            Message::InvocationResult {
                invocation_id,
                function_id: "bench.echo".to_string(),
                result: None,
                error: Some(ErrorBody {
                    code: "timeout".to_string(),
                    message: "Function execution timed out after 30s".to_string(),
                    stacktrace: None,
                    details: None,
                }),
                traceparent: None,
                baggage: None,
                matched: None,
                delivered: false,
            },
        ),
        (
            "WorkerRegistered",
            Message::WorkerRegistered {
                worker_id: Uuid::new_v4().to_string(),
                reattach_token: Some(Uuid::new_v4().to_string()),
                features: Vec::new(),
            },
        ),
    ]
}

fn protocol_serialize_benchmark(c: &mut Criterion) {
    let messages = build_messages();
    let mut group = c.benchmark_group("protocol_serialize");

    for (label, message) in &messages {
        let json = serde_json::to_string(message).expect("serialize");
        group.throughput(Throughput::Bytes(json.len() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(label), message, |b, msg| {
            b.iter(|| serde_json::to_string(msg).expect("serialize"));
        });
    }

    group.finish();
}

fn protocol_deserialize_benchmark(c: &mut Criterion) {
    let messages = build_messages();
    let mut group = c.benchmark_group("protocol_deserialize");

    for (label, message) in &messages {
        let json = serde_json::to_string(message).expect("serialize");
        group.throughput(Throughput::Bytes(json.len() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(label), &json, |b, json| {
            b.iter(|| Message::from_frame(json).expect("deserialize"));
        });
    }

    group.finish();
}

fn protocol_deserialize_payload_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("protocol_deserialize_payload");

    for (label, size) in common::payload_sizes() {
        let call = json!({
            "type": "invokefunction",
            "invocation_id": Uuid::new_v4(),
            "function_id": "bench.echo",
            "data": common::sized_rows_payload(size),
            "traceparent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        })
        .to_string();
        group.throughput(Throughput::Bytes(call.len() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(label), &call, |b, call| {
            b.iter(|| Message::from_frame(call).expect("deserialize"));
        });
    }

    group.finish();
}

/// What the engine does with a frame off a worker's socket: `type` first as
/// Node, Rust and the browser write it, and last as Python does.
fn protocol_frame_benchmark(c: &mut Criterion) {
    let mut frames: Vec<(String, String)> = Vec::new();
    for (label, message) in build_messages() {
        if matches!(label, "InvokeFunction" | "InvocationResult") {
            let mut fields = serde_json::to_value(&message).expect("encode");
            let object = fields.as_object_mut().expect("a frame is an object");
            let kind = object.remove("type").expect("a frame has a type");
            object.insert("type".to_string(), kind);
            frames.push((
                label.to_string(),
                serde_json::to_string(&message).expect("serialize"),
            ));
            frames.push((format!("{label}_type_last"), fields.to_string()));
        }
    }
    let invocation_id = Uuid::new_v4();
    frames.push((
        "InvocationResult_1000_rows".to_string(),
        format!(
            r#"{{"type":"invocationresult","invocation_id":"{invocation_id}","function_id":"bench.echo","result":{}}}"#,
            common::rows_payload(1000)
        ),
    ));

    let mut group = c.benchmark_group("protocol_frame");
    for (label, frame) in &frames {
        group.throughput(Throughput::Bytes(frame.len() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(label), frame, |b, frame| {
            b.iter(|| Message::from_frame(frame).expect("deserialize"));
        });
    }
    group.finish();
}

fn protocol_roundtrip_benchmark(c: &mut Criterion) {
    let messages = build_messages();
    let mut group = c.benchmark_group("protocol_roundtrip");

    for (label, message) in &messages {
        let json = serde_json::to_string(message).expect("serialize");
        group.throughput(Throughput::Bytes(json.len() as u64));
        group.bench_with_input(BenchmarkId::from_parameter(label), message, |b, msg| {
            b.iter(|| {
                let json = serde_json::to_string(msg).expect("serialize");
                Message::from_frame(&json).expect("deserialize")
            });
        });
    }

    group.finish();
}

criterion_group!(
    benches,
    protocol_serialize_benchmark,
    protocol_deserialize_benchmark,
    protocol_frame_benchmark,
    protocol_deserialize_payload_benchmark,
    protocol_roundtrip_benchmark,
);
criterion_main!(benches);
