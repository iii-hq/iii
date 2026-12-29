// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

#[path = "publication.rs"]
mod publication;

use super::{TestSocket, WAIT, sdk_options};
use crate::{
    engine::{
        Engine, FX_CHECK, Outbound,
        tests::{
            fx_graph::{connect, enable_fx_delivery, publish_fx},
            next_protocol_frame,
        },
    },
    protocol::{DEFAULT_NAMESPACE, ErrorBody, Message},
    worker_connections::WorkerConnection,
    workers::{
        engine_fn::EngineFunctionsWorker, observability::metrics::ensure_default_meter,
        traits::Worker,
    },
};
use iii_sdk::{
    CallRequest, Error, IIIClient, PayloadFunctionRef, RegisterFunction, current_client,
    protocol::Dispatch, runtime::WorkerMetadata,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    process::Command,
    sync::{Notify, mpsc},
    time::timeout,
};
use uuid::Uuid;

const NS: &str = "sdk-fx-interop";
const SELECT: &str = "interop::select";
const MARKED: &str = "interop::marked";
const INDIRECT: &str = "interop::indirect";
const NARROW: &str = "interop::narrow";
const READ: &str = "orders::get";
const WRITE: &str = "orders::create";
const LEGACY: &str = "orders::legacy";
const ORDER: &str = "order-42";
const RESOURCE: &str = "orders:Orders";

#[derive(Deserialize, JsonSchema)]
struct Selection {
    target: PayloadFunctionRef<String, String>,
}

#[tokio::test]
async fn sdk_routes_bound_payload_references_and_intersects_worker_tiers() {
    isolated(
        "sdk_routes_bound_payload_references_and_intersects_worker_tiers",
        exercise_routes(),
    )
    .await;
}

#[tokio::test]
async fn publication_replacement_and_legacy_interop() {
    isolated(
        "publication_replacement_and_legacy_interop",
        publication::exercise(),
    )
    .await;
}

async fn isolated(name: &str, case: impl std::future::Future<Output = ()>) {
    const CHILD: &str = "III_TEST_SDK_FX_INTEROP_CHILD";
    if std::env::var_os(CHILD).as_deref() == Some(std::ffi::OsStr::new(name)) {
        case.await;
        return;
    }

    // The SDK only accepts an interface path from its process environment. Run
    // this exact test in a child so neither the fixture nor SDK environment leaks
    // into other engine tests. The Unknown function has no interface entry.
    let dir = tempfile::tempdir().unwrap();
    let interface = dir.path().join("interface.json");
    std::fs::write(
        &interface,
        serde_json::to_vec(&json!({"functions": [
            {"id": publication::fixture()["submitted_id"], "grade": "declared", "effects": []},
            {"id": MARKED, "grade": "declared", "effects": []},
            {"id": INDIRECT, "grade": "declared", "effects": []},
            {"id": NARROW, "grade": "declared", "effects": []},
            {"id": READ, "grade": "declared", "effects": [{"kind": "read", "name": RESOURCE}]},
            {"id": WRITE, "grade": "declared", "effects": [{"kind": "write", "name": RESOURCE}]}
        ]}))
        .unwrap(),
    )
    .unwrap();
    let (_, module) = module_path!().split_once("::").unwrap();
    let test = format!("{module}::{name}");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &test, "--nocapture"])
        .current_dir(dir.path())
        .env_clear()
        .env(CHILD, name)
        .env("III_INTERFACE", &interface)
        .kill_on_drop(true);
    for key in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
    ] {
        let path = dir.path().join(key);
        std::fs::create_dir(&path).unwrap();
        command.env(key, path);
    }
    let output = timeout(Duration::from_secs(60), command.output())
        .await
        .expect("isolated SDK interop test timed out")
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "SDK interop child {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
}

async fn exercise_routes() {
    ensure_default_meter();
    let engine = Arc::new(Engine::new());
    EngineFunctionsWorker::new(engine.clone()).register_functions(engine.clone());
    let socket = TestSocket::start(&engine).await;
    let support = worker(
        &socket,
        "support",
        Some(json!({"tiers": [{
            "name": "support-reader", "grade": "declared",
            "effects": {"read": "all", "connects": "all"}, "unknown": [LEGACY]
        }]})),
    );
    let relay = worker(&socket, "relay", None);
    let strict = worker(
        &socket,
        "strict",
        Some(json!({"tiers": [{
            "name": "strict-reader", "grade": "declared",
            "effects": {"read": "all", "connects": "all"}
        }]})),
    );
    let store = worker(&socket, "store", None);
    for client in [&support, &relay, &strict, &store] {
        client.wait_until_registered(WAIT).await.unwrap();
    }
    let published = Arc::new(Notify::new());
    let ready = published.clone();
    engine
        .functions
        .set_change_listener(Arc::new(move |_, ns, _| {
            if ns == NS {
                ready.notify_one();
            }
        }));

    let selects = Arc::new(AtomicUsize::new(0));
    let marked = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let indirect = Arc::new(AtomicUsize::new(0));
    let narrowed = Arc::new(AtomicUsize::new(0));
    let unknown = Arc::new(AtomicUsize::new(0));

    // No SDK registers a function with a bound: a raw connection hosts this one.
    let (selector, mut frames) = connect(&engine, NS).await;
    enable_fx_delivery(&selector);
    let publication = publish_fx(
        &engine,
        &selector,
        &mut frames,
        bounded(
            json!({"type": "registerfunction", "id": SELECT, "bound": "read-only"}),
            Some(selection_schema()),
        ),
    )
    .await;
    let host = tokio::spawn(serve_select(
        engine.clone(),
        selector,
        frames,
        publication,
        selects.clone(),
    ));

    // The same selector without the bound, through the SDK.
    let started = marked.clone();
    relay.register_function(
        MARKED,
        RegisterFunction::new_async(move |input: Selection| {
            started.fetch_add(1, Ordering::Relaxed);
            async move {
                let order = input.target.call(ORDER.to_owned()).await?;
                let held = call(&current_client()?, FX_CHECK, json!({})).await?;
                Ok(json!({"order": order, "scopes": held["scopes"]}))
            }
        }),
    );
    relay.register_function(INDIRECT, forward(&indirect));
    strict.register_function(NARROW, forward(&narrowed));
    store.register_function(READ, counted_echo(&reads));
    store.register_function(WRITE, counted_echo(&writes));
    store.register_function(LEGACY, counted_echo(&unknown));

    timeout(WAIT, async {
        while [SELECT, MARKED, INDIRECT, NARROW, READ, WRITE, LEGACY]
            .into_iter()
            .any(|id| engine.functions.get(NS, id).is_none())
        {
            published.notified().await;
        }
    })
    .await
    .expect("worker function publication");

    let read = call(&support, SELECT, json!({"target": READ}))
        .await
        .unwrap();
    assert_eq!(read["order"], ORDER);
    assert_eq!(read["scopes"][0]["origin"], json!({"worker": "support"}));
    assert_eq!(read["scopes"][1]["origin"], json!({"bound": SELECT}));
    assert_eq!(reads.load(Ordering::Relaxed), 1);

    // The reference of the SDK takes the caller's tier too, and adds no scope.
    let read_marked = call(&support, MARKED, json!({"target": READ}))
        .await
        .unwrap();
    assert_eq!(read_marked["order"], ORDER);
    assert_eq!(read_marked["scopes"], json!([read["scopes"][0]]));
    assert_eq!(reads.load(Ordering::Relaxed), 2);
    let refusal = denial(call(&support, MARKED, json!({"target": WRITE})).await)
        .details
        .unwrap();
    assert_eq!(refusal["tier_from"], json!({"worker": "support"}));
    assert_eq!(marked.load(Ordering::Relaxed), 1);
    assert_eq!(writes.load(Ordering::Relaxed), 0);

    // Keep the same published selector and change only the reference string.
    let input = json!({"target": WRITE});
    let preview = call(
        &support,
        FX_CHECK,
        json!({"calls": [{"function_id": SELECT, "namespace": NS, "payload": input}]}),
    )
    .await
    .unwrap();
    let refused = denial(call(&support, SELECT, input.clone()).await);
    // No application call runs between preview and entry refusal, so the graph
    // version must match too. This compares the full structured wire error.
    assert_eq!(preview["scopes"], json!([read["scopes"][0]]));
    assert_eq!(
        preview["decisions"],
        json!([{"function_id": SELECT, "namespace": NS, "allowed": false, "error": refused}]),
    );
    let details = refused.details.unwrap();
    assert_eq!(
        details["missing"],
        json!([{"kind": "write", "name": RESOURCE}])
    );
    assert_eq!(details["grade_found"], "declared");
    assert_eq!(details["path"], json!([SELECT]));
    assert_eq!(selects.load(Ordering::Relaxed), 1);
    assert_eq!(writes.load(Ordering::Relaxed), 0);

    let direct = denial(call(&support, WRITE, json!(ORDER)).await)
        .details
        .unwrap();
    assert_eq!(direct["tier_from"], json!({"worker": "support"}));
    assert_eq!(writes.load(Ordering::Relaxed), 0);

    // The bound is enforced even when the caller has no tier.
    let bound = denial(call(&relay, SELECT, input).await).details.unwrap();
    assert_eq!(bound["tier_from"], json!({"bound": SELECT}));
    assert_eq!(selects.load(Ordering::Relaxed), 1);
    assert_eq!(writes.load(Ordering::Relaxed), 0);

    // This intermediary has no tier or bound and no learned edge yet. Its
    // first handler starts, but the correlated child still holds support's scope.
    let through_relay = denial(call(&support, INDIRECT, json!(WRITE)).await)
        .details
        .unwrap();
    assert_eq!(through_relay["tier_from"], json!({"worker": "support"}));
    assert_eq!(through_relay["path"], json!([INDIRECT, WRITE]));
    assert_eq!(indirect.load(Ordering::Relaxed), 1);
    assert_eq!(writes.load(Ordering::Relaxed), 0);

    // Support explicitly admits this Unknown function. The strict intermediary
    // does not: its own worker scope narrows the inherited exception.
    assert_eq!(call(&support, LEGACY, json!(ORDER)).await.unwrap(), ORDER);
    let through_strict = denial(call(&support, NARROW, json!(LEGACY)).await)
        .details
        .unwrap();
    assert_eq!(through_strict["tier_from"], json!({"worker": "strict"}));
    assert_eq!(through_strict["grade_found"], "unknown");
    assert_eq!(through_strict["path"], json!([NARROW, LEGACY]));
    assert_eq!(narrowed.load(Ordering::Relaxed), 1);
    assert_eq!(unknown.load(Ordering::Relaxed), 1);

    // The same indirect route works without an incoming tier, even after the
    // restricted call learned the write edge. Force the first hop onto the wire.
    assert_eq!(call(&relay, INDIRECT, json!(WRITE)).await.unwrap(), ORDER);
    assert_eq!(indirect.load(Ordering::Relaxed), 2);
    assert_eq!(writes.load(Ordering::Relaxed), 1);

    for client in [&support, &relay, &strict, &store] {
        client.shutdown_async().await;
    }
    host.abort();
    socket.shutdown().await;
}

fn selection_schema() -> Value {
    json!(schemars::schema_for!(Selection))
}

/// `frame`, a registration with a bound, with the evidence that an SDK takes from
/// its interface file.
fn bounded(mut frame: Value, request_format: Option<Value>) -> Message {
    assert!(frame.get("bound").is_some());
    frame["effects"] = json!({"list": [], "grade": "declared"});
    if let Some(request_format) = request_format {
        frame["request_format"] = request_format;
    }
    serde_json::from_value(frame).unwrap()
}

async fn send(engine: &Engine, worker: &WorkerConnection, frame: Value) {
    engine
        .router_msg(worker, &serde_json::from_value(frame).unwrap())
        .await
        .unwrap();
}

/// The handler of [`SELECT`]: it calls the reference and answers the order, and
/// the scopes that it holds.
async fn serve_select(
    engine: Arc<Engine>,
    host: WorkerConnection,
    mut frames: mpsc::Receiver<Outbound>,
    publication: Uuid,
    started: Arc<AtomicUsize>,
) {
    while let Some(frame) = frames.recv().await {
        let Some(Message::InvokeFunction {
            invocation_id: Some(parent),
            function_id,
            data,
            fx_context: Some(scope),
            publication_id: Some(stamp),
            ..
        }) = frame.into_message()
        else {
            panic!("expected a scoped delivery");
        };
        assert_eq!((function_id.as_str(), stamp), (SELECT, publication));
        started.fetch_add(1, Ordering::Relaxed);
        let mut results = Vec::new();
        for (target, namespace, data) in [
            (data["target"].as_str().unwrap(), NS, json!(ORDER)),
            (FX_CHECK, DEFAULT_NAMESPACE, json!({})),
        ] {
            let child = Uuid::new_v4();
            send(
                &engine,
                &host,
                json!({
                    "type": "invokefunction", "function_id": target, "namespace": namespace,
                    "invocation_id": child, "data": data, "fx_context": scope,
                    "caller": {"function_id": SELECT, "invocation_id": parent}
                }),
            )
            .await;
            let Message::InvocationResult {
                invocation_id,
                result: Some(result),
                error: None,
                ..
            } = next_protocol_frame(&mut frames).await
            else {
                panic!("expected the result of {target}");
            };
            assert_eq!(invocation_id, child);
            results.push(result);
        }
        send(
            &engine,
            &host,
            json!({
                "type": "invocationresult", "function_id": SELECT, "invocation_id": parent,
                "result": {"order": results[0], "scopes": results[1]["scopes"]}
            }),
        )
        .await;
    }
}

fn worker(socket: &TestSocket, name: &str, fx: Option<Value>) -> IIIClient {
    iii_sdk::register_worker(
        &socket.url,
        iii_sdk::InitOptions {
            namespace: Some(NS.into()),
            metadata: Some(WorkerMetadata {
                name: name.into(),
                ..Default::default()
            }),
            fx,
            ..sdk_options()
        },
    )
}

async fn call(client: &IIIClient, id: &str, payload: Value) -> Result<Value, Error> {
    client
        .call(
            CallRequest::new(id, payload)
                .dispatch(Dispatch::Remote)
                .timeout(WAIT),
        )
        .await
}

fn counted_echo(calls: &Arc<AtomicUsize>) -> RegisterFunction {
    let calls = calls.clone();
    RegisterFunction::new(move |value: Value| {
        calls.fetch_add(1, Ordering::Relaxed);
        Ok(value)
    })
}

fn forward(calls: &Arc<AtomicUsize>) -> RegisterFunction {
    let calls = calls.clone();
    RegisterFunction::new_async(move |target: String| {
        calls.fetch_add(1, Ordering::Relaxed);
        async move { call(&current_client()?, &target, json!(ORDER)).await }
    })
}

fn denial(result: Result<Value, Error>) -> ErrorBody {
    let Err(Error::Remote {
        code,
        message,
        stacktrace,
        details: Some(details),
    }) = result
    else {
        panic!("expected a structured FX denial, got {result:?}");
    };
    assert_eq!(code, "FX_DENIED");
    ErrorBody {
        code,
        message,
        stacktrace,
        details: Some(details),
    }
}
