//! `engine::queue::enqueue` has the queue worker run a function on its own,
//! trusted connection: a session of a listener with `rbac` queues only what it
//! may call itself.

mod observe_support;

use observe_support::{
    Client, Setup, TestEngine, in_process, registered, spawn, unrestricted_listener,
};
use serde_json::{Value, json};

const ENQUEUE: &str = "engine::queue::enqueue";

/// An engine whose listener `t.port` grants everything in `default` but
/// `secret::read`, and `jobs::*` and the queue in `acme`, with a queue worker next to it.
async fn with_queue() -> (TestEngine, u16, Client) {
    let t = spawn(Setup {
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "expose_functions": ["match(\"*\")"],
        })),
        ..Setup::default()
    })
    .await;
    in_process(&t.engine, "test::auth", |_| {
        json!({
            "namespaces": { "default": [], "acme": ["jobs::*", ENQUEUE] },
            "forbidden_functions": ["secret::read"],
        })
    });
    let trusted = unrestricted_listener(&t).await;
    let mut queue = Client::connect(trusted, "queue", true).await;
    queue.register_function(ENQUEUE).await;
    registered(&t.engine, "default", ENQUEUE).await;
    (t, trusted, queue)
}

/// The `data` of an `engine::queue::enqueue` call for `function_id`.
fn job(function_id: &str) -> Value {
    json!({
        "queue": "jobs",
        "function_id": function_id,
        "data": { "n": 1 },
        "messageReceiptId": "r-1",
    })
}

fn job_in(namespace: Value, function_id: &str) -> Value {
    let mut job = job(function_id);
    job["namespace"] = namespace;
    job
}

async fn refused(client: &mut Client, function_id: &str, data: Value, extra: Value) {
    let what = format!("{function_id} {data} {extra}");
    let call = client.call_with(function_id, data, extra).await;
    let result = client.result(call).await;
    assert_eq!(result["error"]["code"], "FORBIDDEN", "{what}: {result}");
}

/// The next job the queue worker is given.
async fn queued(queue: &mut Client) -> Value {
    queue
        .serve(ENQUEUE, json!({ "messageReceiptId": "r-1" }))
        .await["data"]
        .clone()
}

#[tokio::test]
async fn a_session_queues_only_what_it_may_call() {
    let (t, _, mut queue) = with_queue().await;
    let mut client = Client::connect(t.port, "client", true).await;

    for data in [
        job("secret::read"),
        job_in(Value::Null, "secret::read"),
        job_in(json!("acme"), "secret::read"),
        job_in(json!("acme"), "orders::create"),
        job_in(json!("other"), "jobs::run"),
    ] {
        refused(&mut client, ENQUEUE, data, json!({})).await;
    }

    // None of them reached the queue: the first job is the one it may call.
    for data in [
        job("orders::create"),
        job_in(Value::Null, "orders::create"),
        job_in(json!("acme"), "jobs::run"),
    ] {
        let call = client.call(ENQUEUE, data.clone()).await;
        let mut seen = queued(&mut queue).await;
        seen.as_object_mut().unwrap().remove("_caller_worker_id");
        assert_eq!(seen, data);
        assert_eq!(
            client.result(call).await["result"]["messageReceiptId"],
            "r-1"
        );
    }
}

/// A worker reads a job from more than an object with these two strings: serde
/// takes an array for a struct.
#[tokio::test]
async fn a_job_the_engine_cannot_read_is_refused() {
    let (t, _, mut queue) = with_queue().await;
    let mut client = Client::connect(t.port, "client", true).await;
    for data in [
        json!(["jobs", "secret::read", { "n": 1 }, "r-1"]),
        json!({ "queue": "jobs", "data": {}, "messageReceiptId": "r-1" }),
        json!({ "queue": "jobs", "function_id": ["secret::read"], "data": {} }),
        job_in(json!(["acme"]), "orders::create"),
        json!("secret::read"),
        Value::Null,
    ] {
        refused(&mut client, ENQUEUE, data, json!({})).await;
    }
    client.call(ENQUEUE, job("orders::create")).await;
    assert_eq!(queued(&mut queue).await["function_id"], "orders::create");
}

/// An `engine::*` function acts for the connection that calls it, which would
/// be the queue worker's: it would register that worker under another name, or
/// queue a job the session may not.
#[tokio::test]
async fn a_session_queues_no_engine_function() {
    let (t, _, mut queue) = with_queue().await;
    let mut client = Client::connect(t.port, "client", true).await;
    let mut nested = job(ENQUEUE);
    nested["data"] = job("secret::read");
    for data in [
        nested,
        job("engine::workers::register"),
        job("engine::observers::dispose"),
    ] {
        refused(&mut client, ENQUEUE, data, json!({})).await;
    }
    let enqueue = json!({ "action": { "type": "enqueue", "queue": "jobs" } });
    for (function_id, data) in [
        (ENQUEUE, job("secret::read")),
        ("engine::workers::register", json!({ "name": "client" })),
    ] {
        refused(&mut client, function_id, data, enqueue.clone()).await;
    }

    client
        .call_with("orders::create", json!({ "n": 1 }), enqueue)
        .await;
    assert_eq!(queued(&mut queue).await["function_id"], "orders::create");
}

/// The host of a function chooses the data of a call through an observer: a job in it passes the
/// limits of the session that made the observer, and those of the host itself.
#[tokio::test]
async fn an_observer_queues_only_what_the_sessions_behind_it_may_call() {
    let (t, trusted, mut queue) = with_queue().await;
    let observer = |id: &str| {
        json!({
            "id": id,
            "source": { "function_id": "client::source" },
            "target": { "function_id": ENQUEUE },
        })
    };
    let through = |id: &str| json!({ "activation": { "observer_id": id } });
    let mut client = Client::connect(t.port, "client", true).await;
    client.register_function("client::source").await;
    registered(&t.engine, "default", "client::source").await;
    client.observe_active(observer("own")).await;
    let mut worker = Client::connect(trusted, "worker", true).await;
    worker.observe_active(observer("trusted")).await;

    for id in ["own", "trusted"] {
        for data in [
            job("secret::read"),
            job_in(json!("acme"), "orders::create"),
            job("engine::workers::register"),
            json!(["jobs", "secret::read", {}, "r-1"]),
        ] {
            refused(&mut client, ENQUEUE, data, through(id)).await;
        }
        client
            .call_with(ENQUEUE, job("orders::create"), through(id))
            .await;
        assert_eq!(queued(&mut queue).await["function_id"], "orders::create");
    }

    // An observer that a connection without limits made follows the session that takes it over.
    worker.register_function("worker::source").await;
    registered(&t.engine, "default", "worker::source").await;
    let mut kept = observer("kept");
    kept["source"]["function_id"] = json!("worker::source");
    worker.observe_active(kept).await;
    let previous = (worker.worker_id, worker.reattach_token.clone());
    worker.disconnect().await;
    let mut worker = Client::connect_with(t.port, "worker", true, Some(previous)).await;
    worker.register_function("worker::source").await;
    worker.state_becomes("kept", "active").await;
    refused(&mut worker, ENQUEUE, job("secret::read"), through("kept")).await;
}

/// The queue worker may be in another namespace than `default`.
#[tokio::test]
async fn a_queue_worker_of_another_namespace_gets_no_other_job() {
    let (t, trusted, _default) = with_queue().await;
    let mut queue = Client::open(trusted, "acme-queue").await;
    queue
        .send(json!({
            "type": "invokefunction",
            "function_id": "engine::workers::register",
            "data": { "name": "acme-queue", "namespace": "acme" },
        }))
        .await;
    queue.register_function(ENQUEUE).await;
    registered(&t.engine, "acme", ENQUEUE).await;

    let mut client = Client::connect(t.port, "client", true).await;
    let there = json!({ "namespace": "acme" });
    for data in [job("secret::read"), job_in(json!("acme"), "orders::create")] {
        refused(&mut client, ENQUEUE, data, there.clone()).await;
    }
    client
        .call_with(ENQUEUE, job_in(json!("acme"), "jobs::run"), there)
        .await;
    assert_eq!(queued(&mut queue).await["function_id"], "jobs::run");
}

/// Nobody waits for the answer of a `void` call: the refusal is that no job arrives.
#[tokio::test]
async fn a_void_call_queues_no_other_job() {
    let (t, _, mut queue) = with_queue().await;
    let mut client = Client::connect(t.port, "client", true).await;
    let void = json!({ "action": { "type": "void" } });
    for function_id in [
        "secret::read",
        "engine::workers::register",
        "orders::create",
    ] {
        client
            .call_with(ENQUEUE, job(function_id), void.clone())
            .await;
    }
    assert_eq!(queued(&mut queue).await["function_id"], "orders::create");
}

/// The queue worker may call its own private functions, and would for a job.
#[tokio::test]
async fn a_session_queues_no_private_function() {
    let (t, _, mut queue) = with_queue().await;
    queue
        .register_function_with(json!({
            "type": "registerfunction", "id": "queue::on-message", "private": true
        }))
        .await;
    registered(&t.engine, "default", "queue::on-message").await;
    let mut client = Client::connect(t.port, "client", true).await;
    refused(&mut client, "queue::on-message", json!({}), json!({})).await;
    refused(&mut client, ENQUEUE, job("queue::on-message"), json!({})).await;
    let enqueue = json!({ "action": { "type": "enqueue", "queue": "jobs" } });
    refused(&mut client, "queue::on-message", json!({}), enqueue).await;
}

/// A listener with `expose_functions` alone forbids no function by name, and its sessions have
/// limits all the same.
#[tokio::test]
async fn a_session_of_exposed_functions_queues_no_other_one() {
    let t = spawn(Setup {
        rbac: Some(json!({
            "expose_functions": [format!("match(\"{ENQUEUE}\")"), "match(\"orders::*\")"],
        })),
        ..Setup::default()
    })
    .await;
    let trusted = unrestricted_listener(&t).await;
    let mut queue = Client::connect(trusted, "queue", true).await;
    queue.register_function(ENQUEUE).await;
    registered(&t.engine, "default", ENQUEUE).await;
    let mut client = Client::connect(t.port, "client", true).await;
    for function_id in ["secret::read", "engine::workers::register"] {
        refused(&mut client, ENQUEUE, job(function_id), json!({})).await;
    }
    client.call(ENQUEUE, job("orders::create")).await;
    assert_eq!(queued(&mut queue).await["function_id"], "orders::create");
}

/// Without `rbac`, only the functions that go by who calls them stay closed: see
/// `queued_own_connection_e2e`.
#[tokio::test]
async fn a_worker_of_a_listener_without_rbac_queues_any_other_function() {
    let (_t, trusted, mut queue) = with_queue().await;
    let mut worker = Client::connect(trusted, "worker", true).await;
    refused(
        &mut worker,
        ENQUEUE,
        job("engine::workers::register"),
        json!({}),
    )
    .await;
    for function_id in ["secret::read", "engine::functions::list"] {
        worker.call(ENQUEUE, job(function_id)).await;
        assert_eq!(queued(&mut queue).await["function_id"], function_id);
    }
}
