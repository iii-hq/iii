//! The engine functions that act on the connection that calls them
//! (`engine::workers::register`, `engine::channels::create`) or that look at who calls them
//! (`engine::observers::dispose`, `engine::fx::clear-breach`, `engine::workers::handover`) are for a
//! call: a queued job is a call of the queue worker. Over real WebSockets, with a worker that
//! provides `engine::queue::enqueue`.

mod observe_support;

use std::time::Duration;

use observe_support::{Client, Setup, TestEngine, registered, spawn, unrestricted_listener};
use serde_json::{Value, json};

const PROVIDER: &str = "engine::queue::enqueue";
const BY_CALLER: [&str; 5] = [
    "engine::workers::register",
    "engine::channels::create",
    "engine::observers::dispose",
    "engine::fx::clear-breach",
    "engine::workers::handover",
];

/// An engine with a queue worker, and a client on a listener with `rbac` and on one without.
async fn queued() -> (TestEngine, Client, [Client; 2]) {
    let t = spawn(Setup {
        rbac: Some(json!({ "expose_functions": [
            "match(\"client::*\")",
            "match(\"mail::*\")",
            "match(\"engine::queue::*\")",
        ] })),
        ..Setup::default()
    })
    .await;
    let trusted = unrestricted_listener(&t).await;
    let mut queue = Client::connect(trusted, "queue", true).await;
    for function in [PROVIDER, "mail::send"] {
        queue.register_function(function).await;
        registered(&t.engine, "default", function).await;
    }
    let clients = [
        Client::connect(t.port, "client", true).await,
        Client::connect(trusted, "trusted", true).await,
    ];
    (t, queue, clients)
}

fn job(function_id: &str, data: Value) -> Value {
    json!({ "queue": "default", "function_id": function_id, "data": data })
}

fn of_provider(frame: &Value) -> bool {
    frame["type"] == "invokefunction" && frame["function_id"] == PROVIDER
}

fn assert_refused(answer: &Value, function_id: &str) {
    assert_eq!(answer["error"]["code"], "FORBIDDEN", "{answer}");
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(message.contains(function_id), "{message}");
    assert!(message.contains("not through a queue"), "{message}");
}

#[tokio::test]
async fn a_function_that_goes_by_its_caller_is_not_queued() {
    let (_t, mut queue, clients) = queued().await;
    for mut client in clients {
        for function in BY_CALLER {
            let data = json!({ "name": "other" });
            let enqueue = json!({ "action": { "type": "enqueue", "queue": "default" } });
            let call = client.call_with(function, data.clone(), enqueue).await;
            assert_refused(&client.result(call).await, function);

            let one = job(function, data);
            for input in [one.clone(), job(PROVIDER, one)] {
                let call = client.call(PROVIDER, input).await;
                assert_refused(&client.result(call).await, function);
            }
        }
        // By a call, it acts on the connection of the client.
        let call = client.call("engine::channels::create", json!({})).await;
        assert!(client.result(call).await["result"]["writer"].is_object());
    }
    assert!(!queue.has_seen(of_provider));
}

#[tokio::test]
async fn each_other_job_goes_to_the_queue_worker() {
    let (_t, mut queue, clients) = queued().await;
    for (index, mut client) in clients.into_iter().enumerate() {
        let enqueue = json!({ "action": { "type": "enqueue", "queue": "default" } });
        let call = client.call_with("mail::send", json!({}), enqueue).await;
        let seen = queue.serve(PROVIDER, json!("queued")).await;
        assert_eq!(seen["data"]["function_id"], "mail::send");
        let receipt = client.result(call).await;
        assert!(
            receipt["result"]["messageReceiptId"].is_string(),
            "{receipt}"
        );

        let mut open = vec![
            job("mail::send", json!({})),
            job(PROVIDER, job("mail::send", json!({}))),
        ];
        let unnamed = [
            job(PROVIDER, json!({ "queue": "default" })),
            json!({ "queue": "default" }),
            json!({ "queue": "default", "function_id": "mail::send", "namespace": " " }),
        ];
        // The engine needs the name for the grants of `rbac`. Without them, the queue worker
        // answers for a job that names no function.
        if index == 0 {
            for input in unnamed {
                let call = client.call(PROVIDER, input.clone()).await;
                let answer = client.result(call).await;
                assert_eq!(answer["error"]["code"], "FORBIDDEN", "{input}");
            }
        } else {
            open.extend(unnamed);
        }
        for input in open {
            let call = client.call(PROVIDER, input.clone()).await;
            let seen = queue.serve(PROVIDER, json!("queued")).await;
            for (key, value) in input.as_object().into_iter().flatten() {
                assert_eq!(seen["data"][key], *value);
            }
            assert_eq!(client.result(call).await["result"], "queued");
        }
    }
}

/// `queue` calls `source`, which `client` hosts, with `input`.
async fn fire(queue: &mut Client, client: &mut Client, source: &str, input: Value) {
    let call = queue.call(source, input).await;
    client.serve(source, Value::Null).await;
    queue.result(call).await;
}

/// Waits until the observer `id` has `count` activations that the engine refused.
async fn refused_activations(client: &mut Client, id: &str, count: u64) {
    let mut failures = Value::Null;
    for _ in 0..200 {
        let call = client
            .call("engine::observers::get", json!({ "id": id }))
            .await;
        failures = client.result(call).await["result"]["activation_failures"].clone();
        if failures == json!({ "FX_DENIED": count }) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{id}: {failures}");
}

#[tokio::test]
async fn an_observer_does_not_queue_it_either() {
    let (t, mut queue, clients) = queued().await;
    for (index, mut client) in clients.into_iter().enumerate() {
        let source = format!("client::tick{index}");
        client.register_function(&source).await;
        registered(&t.engine, "default", &source).await;
        let id = format!("jobs-{index}");
        // The input of the source is the job.
        client
            .observe_active(json!({
                "id": id,
                "source": { "function_id": source, "deliver": "input" },
                "target": { "function_id": PROVIDER },
            }))
            .await;
        for function in BY_CALLER {
            fire(&mut queue, &mut client, &source, job(function, json!({}))).await;
        }
        refused_activations(&mut queue, &id, BY_CALLER.len() as u64).await;
        // The engine does not read the names of an event as deep as this one.
        let deep = (0..70).fold(json!({}), |inner, _| json!({ "in": inner }));
        let data = job(BY_CALLER[0], deep);
        fire(&mut queue, &mut client, &source, data).await;
        refused_activations(&mut queue, &id, BY_CALLER.len() as u64 + 1).await;

        // The host of the source gives the job.
        let through = json!({ "activation": { "observer_id": id } });
        for function in BY_CALLER {
            let input = job(function, json!({}));
            let call = client.call_with(PROVIDER, input, through.clone()).await;
            assert_refused(&client.result(call).await, function);
        }

        let other = job("mail::send", json!({ "n": index }));
        fire(&mut queue, &mut client, &source, other.clone()).await;
        let seen = queue.serve(PROVIDER, json!("queued")).await;
        assert_eq!(seen["data"], other, "the first one that the provider gets");
        let call = client.call_with(PROVIDER, other.clone(), through).await;
        let seen = queue.serve(PROVIDER, json!("queued")).await;
        assert_eq!(seen["data"], other);
        assert_eq!(client.result(call).await["result"], "queued");
    }
    assert!(!queue.has_seen(of_provider));
}

/// Jobs of `function` as the queue worker can read them, and as it reads another function or none.
fn forms(function: &str) -> (Vec<Value>, [Value; 2]) {
    let one = job(function, json!({ "name": "other" }));
    let list = json!(["default", function, { "name": "other" }, "r-1"]);
    let mut refused = vec![
        one.clone(),
        list.clone(),
        json!([one]),
        job(PROVIDER, one.clone()),
        job(PROVIDER, list),
        job(PROVIDER, job(PROVIDER, one.clone())),
    ];
    for namespace in [
        json!(null),
        json!(""),
        json!(" "),
        json!(1),
        json!("orders"),
    ] {
        for mut job in [one.clone(), job(PROVIDER, one.clone())] {
            job["namespace"] = namespace.clone();
            refused.push(job);
        }
    }
    let other = job(&format!(" {function}"), json!({}));
    (refused, [other, json!({ "jobs": [one] })])
}

#[tokio::test]
async fn each_form_of_a_job_has_the_same_answer() {
    let (t, mut queue, clients) = queued().await;
    let mut refused = vec![json!("job"), json!(3), json!([]), Value::Null];
    refused.push(json!(["default", "mail::send", {}, "r-1"]));
    let open = [json!([1, 2]), json!("text"), Value::Null].map(|data| job("mail::send", data));
    // Jobs that name no function, or one that nobody has.
    let mut others = vec![json!({ "queue": "default" })];
    for (more, other) in BY_CALLER.map(forms) {
        refused.extend(more);
        others.extend(other);
    }
    for (index, mut client) in clients.into_iter().enumerate() {
        // The first client has the grants of `rbac`, which open none of the others.
        let (mut refused, mut open) = (refused.clone(), open.to_vec());
        if index == 0 { &mut refused } else { &mut open }.extend(others.clone());
        let source = format!("client::tick{index}");
        client.register_function(&source).await;
        registered(&t.engine, "default", &source).await;
        let id = format!("jobs-{index}");
        client
            .observe_active(json!({
                "id": id,
                "source": { "function_id": source, "deliver": "input" },
                "target": { "function_id": PROVIDER },
            }))
            .await;
        let ways = [
            json!({}),
            json!({ "action": { "type": "enqueue", "queue": "default" } }),
            json!({ "activation": { "observer_id": id } }),
        ];
        for input in &refused {
            for way in &ways {
                let call = client.call_with(PROVIDER, input.clone(), way.clone()).await;
                let answer = client.result(call).await;
                assert_eq!(answer["error"]["code"], "FORBIDDEN", "{input} {way}");
            }
            fire(&mut queue, &mut client, &source, input.clone()).await;
        }
        refused_activations(&mut queue, &id, refused.len() as u64).await;
        for input in &open {
            for way in &ways {
                let call = client.call_with(PROVIDER, input.clone(), way.clone()).await;
                queue.serve(PROVIDER, json!("queued")).await;
                let answer = client.result(call).await;
                assert!(answer["error"].is_null(), "{input} {way}: {answer}");
            }
            fire(&mut queue, &mut client, &source, input.clone()).await;
            let seen = queue.serve(PROVIDER, json!("queued")).await;
            assert_eq!(seen["data"], *input);
        }
    }
    assert!(!queue.has_seen(of_provider));
}

#[tokio::test]
async fn a_refused_event_uses_no_fire() {
    let (t, mut queue, clients) = queued().await;
    for (index, mut client) in clients.into_iter().enumerate() {
        let source = format!("client::tick{index}");
        client.register_function(&source).await;
        registered(&t.engine, "default", &source).await;
        let id = format!("once-{index}");
        client
            .observe_active(json!({
                "id": id,
                "source": { "function_id": source, "deliver": "input" },
                "target": { "function_id": PROVIDER },
                "max_fires": 1,
            }))
            .await;
        for (count, input) in [(1, job(BY_CALLER[0], json!({}))), (2, json!([]))] {
            fire(&mut queue, &mut client, &source, input).await;
            refused_activations(&mut queue, &id, count).await;
        }
        let other = job("mail::send", json!({ "n": index }));
        fire(&mut queue, &mut client, &source, other.clone()).await;
        let seen = queue.serve(PROVIDER, json!("queued")).await;
        assert_eq!(seen["data"], other);
    }
}
