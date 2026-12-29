//! What a call's payload costs the SDK, in CPU time per call:
//!
//! - `serve/<bytes>/<at a time>`: a worker serves calls the engine routes to
//!   it: the input is read into the function's type, and its result written;
//! - `serve_recorded/<bytes>/<at a time>`: the same, with the payloads
//!   recorded on the call's span (the default once a worker exports traces);
//! - `call/<bytes>/<at a time>`: a worker calls a function of another one and
//!   reads its result.
//!
//! The payload is a list of rows, as a database's answer is; the smallest is
//! one short row. With 64 calls at a time their answers wait for the socket
//! together. The engine is a thread that sends frames made beforehand and
//! counts the answers. What is measured is the CPU time of every other thread
//! of the process, not the time that passes, so waiting is free (Linux only;
//! elsewhere it is the time that passes).
//!
//! `cargo bench -p iii-sdk --bench payload_bench`

use std::{sync::mpsc, time::Duration};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use futures_util::{SinkExt, StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{net::TcpListener, sync::mpsc as async_mpsc};
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

use iii_helpers::observability::OtelConfig;
use iii_sdk::{
    CallRequest, IIIClient, InitOptions, RegisterFunction, WorkerIdentityMode, register_worker,
};

const ENGINE_THREAD: &str = "engine";
const CALL_ID: &str = "0197a3c2-5f1e-4c3a-9b1d-000000000001";
/// Calls as they reach a worker, and as many are waited for.
const AT_A_TIME: [usize; 2] = [1, 64];
const SIZES: [usize; 3] = [100, 10_000, 1_000_000];

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
struct Rows {
    rows: Vec<Row>,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
struct Row {
    id: String,
    name: String,
    position: i64,
    done: bool,
    color: Option<String>,
}

/// As many rows as fit in `bytes` of JSON, and one at least.
fn rows_of(bytes: usize) -> String {
    let mut rows = Vec::new();
    let mut size = 0;
    while rows.is_empty() || size < bytes {
        let position = rows.len();
        let row = Row {
            id: format!("{position:08}"),
            name: format!("Row {position}, \"é\""),
            position: position as i64 * 1000,
            done: position % 2 == 0,
            color: (position % 3 != 0).then(|| "#2f6fed".to_string()),
        };
        size += serde_json::to_string(&row).unwrap().len() + 1;
        rows.push(row);
    }
    serde_json::to_string(&Rows { rows }).unwrap()
}

/// Calls for a worker to serve.
struct Serve {
    frame: Utf8Bytes,
    calls: usize,
    at_a_time: usize,
    done: mpsc::Sender<()>,
}

struct Engine {
    url: String,
    serve: async_mpsc::UnboundedSender<Serve>,
    connected: mpsc::Receiver<()>,
}

impl Engine {
    /// An engine for one worker; `result` answers every call it makes.
    fn start(result: String) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (serve, orders) = async_mpsc::unbounded_channel();
        let (registered, connected) = mpsc::channel();
        std::thread::Builder::new()
            .name(ENGINE_THREAD.into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let listener = TcpListener::from_std(listener).unwrap();
                    run_engine(listener, orders, registered, result).await;
                });
            })
            .unwrap();
        Self {
            url,
            serve,
            connected,
        }
    }

    fn serve(&self, frame: &Utf8Bytes, calls: usize, at_a_time: usize) {
        let (done, finished) = mpsc::channel();
        let order = Serve {
            frame: frame.clone(),
            calls,
            at_a_time,
            done,
        };
        assert!(self.serve.send(order).is_ok(), "the engine runs");
        finished.recv().unwrap();
    }
}

async fn run_engine(
    listener: TcpListener,
    mut orders: async_mpsc::UnboundedReceiver<Serve>,
    registered: mpsc::Sender<()>,
    result: String,
) {
    let (socket, _) = listener.accept().await.unwrap();
    socket.set_nodelay(true).unwrap();
    let worker = tokio_tungstenite::accept_async(socket).await.unwrap();
    // Reading never waits for a write, as in the engine.
    let (mut sink, mut worker) = worker.split();
    let (to_worker, mut frames) = async_mpsc::unbounded_channel();
    // The worker registers its functions after it.
    let hello = r#"{"type":"workerregistered","worker_id":"bench-worker"}"#;
    to_worker.send(hello.into()).unwrap();
    tokio::spawn(async move {
        while let Some(frame) = frames.recv().await {
            if sink.send(Message::Text(frame)).await.is_err() {
                return;
            }
        }
    });
    let mut order: Option<Serve> = None;
    let (mut sent, mut answered) = (0, 0);
    loop {
        let frame = tokio::select! {
            next = orders.recv(), if order.is_none() => {
                let Some(next) = next else { return };
                sent = next.at_a_time.min(next.calls);
                answered = 0;
                for _ in 0..sent {
                    to_worker.send(next.frame.clone()).unwrap();
                }
                order = Some(next);
                continue;
            }
            frame = worker.next() => frame,
        };
        let Some(Ok(Message::Text(text))) = frame else {
            if matches!(frame, Some(Ok(_))) {
                continue;
            }
            return;
        };
        if text.starts_with(r#"{"type":"invocationresult""#) {
            assert!(text.contains(r#""result":"#), "a call failed");
            answered += 1;
            let serving = order.as_ref().expect("an answer to a call");
            if sent < serving.calls {
                sent += 1;
                to_worker.send(serving.frame.clone()).unwrap();
            }
            if answered == serving.calls {
                order.take().unwrap().done.send(()).unwrap();
            }
        } else if text.contains(r#""function_id":"bench::remote""#) {
            let id = text.split(r#""invocation_id":""#).nth(1).unwrap();
            let answer = format!(
                r#"{{"type":"invocationresult","invocation_id":"{}","function_id":"bench::remote","result":{result}}}"#,
                &id[..CALL_ID.len()]
            );
            to_worker.send(answer.into()).unwrap();
        } else if text.contains(r#""type":"registerfunction""#) {
            registered.send(()).unwrap();
        }
    }
}

/// A worker with `bench::rows`, which takes rows and gives them back.
fn worker(engine: &Engine) -> IIIClient {
    let options = InitOptions {
        otel: Some(OtelConfig {
            enabled: Some(false),
            ..OtelConfig::default()
        }),
        identity: WorkerIdentityMode::Explicit,
        ..InitOptions::default()
    };
    let iii = register_worker(&engine.url, options);
    iii.register_function(
        "bench::rows",
        RegisterFunction::new_async(|input: Rows| async move { Ok(input) }),
    );
    engine.connected.recv().unwrap();
    iii
}

/// CPU time of the process so far, but for the engine's thread.
#[cfg(target_os = "linux")]
fn spent() -> Duration {
    let mut spent = 0;
    for thread in std::fs::read_dir("/proc/self/task").unwrap() {
        let thread = thread.unwrap().path();
        let name = std::fs::read_to_string(thread.join("comm")).unwrap_or_default();
        if name.trim() == ENGINE_THREAD {
            continue;
        }
        let times = std::fs::read_to_string(thread.join("schedstat")).unwrap_or_default();
        spent += times
            .split_whitespace()
            .next()
            .and_then(|nanos| nanos.parse::<u64>().ok())
            .unwrap_or(0);
    }
    Duration::from_nanos(spent)
}

#[cfg(not(target_os = "linux"))]
fn spent() -> Duration {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed()
}

fn bench_serve(c: &mut Criterion, group: &str) {
    let engine = Engine::start("null".into());
    let worker = worker(&engine);
    let mut group = c.benchmark_group(group);
    for bytes in SIZES {
        let data = rows_of(bytes);
        group.throughput(Throughput::Bytes(data.len() as u64));
        let frame: Utf8Bytes = format!(
            r#"{{"type":"invokefunction","invocation_id":"{CALL_ID}","function_id":"bench::rows","data":{data}}}"#
        )
        .into();
        for at_a_time in AT_A_TIME {
            let id = BenchmarkId::new(bytes.to_string(), at_a_time);
            group.bench_function(id, |b| {
                b.iter_custom(|calls| {
                    let before = spent();
                    engine.serve(&frame, calls as usize, at_a_time);
                    spent() - before
                })
            });
        }
    }
    group.finish();
    worker.shutdown();
}

fn serve(c: &mut Criterion) {
    bench_serve(c, "serve");
}

fn call(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut group = c.benchmark_group("call");
    for bytes in SIZES {
        let result = rows_of(bytes);
        group.throughput(Throughput::Bytes(result.len() as u64));
        let engine = Engine::start(result);
        let worker = worker(&engine);
        for at_a_time in AT_A_TIME {
            let id = BenchmarkId::new(bytes.to_string(), at_a_time);
            group.bench_function(id, |b| {
                b.iter_custom(|calls| {
                    let before = spent();
                    runtime.block_on(
                        stream::iter(0..calls)
                            .map(|number| {
                                worker.call(CallRequest {
                                    function_id: "bench::remote".into(),
                                    payload: json!({ "page": number }),
                                    action: None,
                                    timeout_ms: None,
                                })
                            })
                            .buffer_unordered(at_a_time)
                            .for_each(|result| async move {
                                result.unwrap();
                            }),
                    );
                    spent() - before
                })
            });
        }
        worker.shutdown();
    }
    group.finish();
}

/// Spans are made and dropped: their export isn't the SDK's cost.
fn serve_recorded(c: &mut Criterion) {
    let tracer = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
    opentelemetry::global::set_tracer_provider(tracer);
    bench_serve(c, "serve_recorded");
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(20);
    // The last sets the process's tracer.
    targets = serve, call, serve_recorded
}
criterion_main!(benches);
