//! A listener's `middleware_function_id` and the observers of the workers it
//! admits, over real WebSockets: a target another worker hosts is called
//! through the middleware, as a call the observing worker makes itself.

mod observe_support;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use iii::observer::ObserversConfig;
use observe_support::{
    Client, Setup, TestEngine, eventually, in_process, registered, spawn, unrestricted_listener,
};
use serde_json::{Value, json};

const MIDDLEWARE: &str = "auth::middleware";

/// An engine whose listener `t.port` has a middleware and grants every
/// function of these tests but `vault::*`, which it grants in `default` with
/// `public` metadata only. The trusted port is next to it.
async fn gated(observers: ObserversConfig) -> (TestEngine, u16) {
    let t = spawn(Setup {
        observers,
        middleware_function_id: Some(MIDDLEWARE.to_string()),
        rbac: Some(json!({
            "expose_functions": [
                "match(\"link::*\")",
                "match(\"orders::*\")",
                "match(\"client::*\")",
                "match(\"engine::*\")",
                { "metadata": { "public": true } },
                { "match": "link::*", "namespace": "acme" },
            ],
        })),
        ..Setup::default()
    })
    .await;
    let trusted = unrestricted_listener(&t).await;
    (t, trusted)
}

/// A worker on `port` that hosts `functions`.
async fn host(t: &TestEngine, port: u16, name: &str, functions: &[&str]) -> Client {
    let mut client = Client::connect(port, name, true).await;
    for function in functions {
        client.register_function(function).await;
        registered(&t.engine, "default", function).await;
    }
    client
}

fn observer(id: &str, source: &str, target: &str) -> Value {
    json!({
        "id": id,
        "source": { "function_id": source, "capture": ["input"] },
        "target": { "function_id": target },
    })
}

async fn info(client: &mut Client, id: &str) -> Value {
    let call = client
        .call("engine::observers::get", json!({ "id": id }))
        .await;
    client.result(call).await["result"].clone()
}

/// Waits until the observer `id` counted one failure, and returns its reason.
async fn failure(client: &mut Client, id: &str) -> Value {
    for _ in 0..200 {
        let failures = info(client, id).await["activation_failures"].clone();
        if failures.as_object().is_some_and(|f| !f.is_empty()) {
            return failures;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("`{id}` counted no failure");
}

/// What `orders` and `client` do to reach `target`: an activation of
/// `obs`, then a call through `tick`, whose error is returned.
async fn try_both(orders: &mut Client, client: &mut Client, target: &str) -> Value {
    fire(orders, json!({})).await;
    let through = json!({ "activation": { "observer_id": "tick" } });
    let call = client.call_with(target, json!({}), through).await;
    client.result(call).await["error"]["code"].clone()
}

fn invokes(function_id: &'static str) -> impl Fn(&Value) -> bool {
    move |f| f["type"] == "invokefunction" && f["function_id"] == function_id
}

/// Calls `orders::create`, hosted and called by trusted workers, once.
async fn fire(orders: &mut Client, input: Value) {
    let call = orders.call("orders::create", input).await;
    orders.serve("orders::create", json!({ "ok": true })).await;
    orders.result(call).await;
}

#[tokio::test]
async fn an_activation_of_another_workers_function_goes_through_the_middleware() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let mut links = host(&t, trusted, "links", &["link::create"]).await;
    let mut orders = host(&t, trusted, "orders", &["orders::create"]).await;
    let mut client = Client::connect(t.port, "client", true).await;
    let mut frame = observer("obs", "orders::create", "link::create");
    frame["metadata"] = json!({ "team": "links" });
    client.observe_active(frame).await;

    fire(&mut orders, json!({ "n": 1 })).await;
    let seen = middleware.invoked(MIDDLEWARE).await;
    let data = &seen["data"];
    assert_eq!(data["function_id"], "link::create", "{seen}");
    assert_eq!(data["namespace"], "default");
    assert_eq!(data["action"], Value::Null);
    assert_eq!(data["context"], json!({}));
    assert_eq!(data["payload"]["observer_id"], "obs");
    assert_eq!(data["payload"]["input"], json!({ "n": 1 }));
    assert_eq!(seen["metadata"], json!({ "team": "links" }));
    assert_eq!(seen["activation"]["observer_id"], "obs");
    assert_eq!(seen["observe_depth"], 1, "the loop guard still counts");
    assert!(!links.has_seen(invokes("link::create")), "not called yet");

    // It forwards the call, as an SDK does: with the depth it runs at.
    let forward = middleware
        .call_with(
            "link::create",
            data["payload"].clone(),
            json!({ "observe_depth": 1 }),
        )
        .await;
    let forwarded = links.serve("link::create", json!("made")).await;
    assert_eq!(forwarded["data"]["input"], json!({ "n": 1 }));
    assert_eq!(middleware.result(forward).await["result"], "made");
    middleware.reply(&seen, json!("made")).await;

    let info = info(&mut client, "obs").await;
    assert_eq!(info["fires"], 1, "{info}");
    assert!(
        info["activation_failures"]
            .as_object()
            .is_none_or(|failures| failures.is_empty()),
        "{info}"
    );
}

/// An observed stream has one reader, the observed function. The SDK of an
/// activation's target hides it, but would open it in a payload a middleware
/// forwards.
#[tokio::test]
async fn the_middleware_gets_a_description_of_an_observed_stream() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let _links = host(&t, trusted, "links", &["link::create"]).await;
    let mut orders = host(&t, trusted, "orders", &["orders::create"]).await;
    let mut client = Client::connect(t.port, "client", true).await;
    client
        .observe_active(observer("obs", "orders::create", "link::create"))
        .await;

    let stream = json!({ "channel_id": "ch-1", "access_key": "key-1", "direction": "write" });
    fire(&mut orders, json!({ "n": 1, "files": [{ "out": stream }] })).await;
    let seen = middleware.invoked(MIDDLEWARE).await;
    assert_eq!(
        seen["data"]["payload"]["input"],
        json!({
            "n": 1,
            "files": [{ "out": { "stream": true, "direction": "write", "id": "ch-1" } }],
        })
    );
    assert!(!seen.to_string().contains("key-1"), "{seen}");
}

#[tokio::test]
async fn an_activation_the_middleware_refuses_never_reaches_the_target() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let mut links = host(&t, trusted, "links", &["link::create"]).await;
    let mut orders = host(&t, trusted, "orders", &["orders::create"]).await;
    let mut client = Client::connect(t.port, "client", true).await;
    client
        .observe_active(observer("obs", "orders::create", "link::create"))
        .await;

    fire(&mut orders, json!({})).await;
    let seen = middleware.invoked(MIDDLEWARE).await;
    middleware
        .reply_error(&seen, "FORBIDDEN", "over the limit")
        .await;
    assert_eq!(
        failure(&mut client, "obs").await,
        json!({ "TARGET_ERROR": 1 })
    );
    assert!(!links.has_seen(invokes("link::create")));
}

/// As a call the worker makes itself, which then fails with
/// `function_not_found`: without its middleware the target is not called.
#[tokio::test]
async fn an_activation_fails_while_the_middleware_is_not_registered() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut links = host(&t, trusted, "links", &["link::create"]).await;
    let mut orders = host(&t, trusted, "orders", &["orders::create"]).await;
    let mut client = Client::connect(t.port, "client", true).await;
    client
        .observe_active(observer("obs", "orders::create", "link::create"))
        .await;

    fire(&mut orders, json!({})).await;
    assert_eq!(
        failure(&mut client, "obs").await,
        json!({ "TARGET_UNAVAILABLE": 1 })
    );
    assert!(!links.has_seen(invokes("link::create")));
}

#[tokio::test]
async fn a_middleware_that_never_answers_times_out_and_frees_the_slot() {
    let (t, trusted) = gated(ObserversConfig {
        activation_timeout_ms: 150,
        ..ObserversConfig::default()
    })
    .await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let _links = host(&t, trusted, "links", &["link::create"]).await;
    let mut orders = host(&t, trusted, "orders", &["orders::create"]).await;
    let mut client = Client::connect(t.port, "client", true).await;
    let mut frame = observer("obs", "orders::create", "link::create");
    frame["max_in_flight"] = json!(1);
    client.observe_active(frame).await;

    fire(&mut orders, json!({ "n": 1 })).await;
    middleware.invoked(MIDDLEWARE).await; // never answered
    assert_eq!(failure(&mut client, "obs").await, json!({ "TIMEOUT": 1 }));
    assert_eq!(waits_on(&t, &middleware).await, 0);
    fire(&mut orders, json!({ "n": 2 })).await;
    let seen = middleware.invoked(MIDDLEWARE).await;
    assert_eq!(seen["data"]["payload"]["input"], json!({ "n": 2 }));
}

/// How many answers the engine waits on from `client`'s connection.
async fn waits_on(t: &TestEngine, client: &Client) -> usize {
    let worker = t.engine.worker_registry.get_worker(&client.worker_id);
    let worker = worker.expect("connected");
    worker.invocations.read().await.len()
}

#[tokio::test]
async fn a_call_through_an_observer_times_out_when_the_middleware_never_answers() {
    let (t, trusted) = gated(ObserversConfig {
        activation_timeout_ms: 150,
        ..ObserversConfig::default()
    })
    .await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let _links = host(&t, trusted, "links", &["link::create"]).await;
    let mut client = host(&t, t.port, "client", &["client::tick"]).await;
    let mut frame = observer("obs", "client::tick", "link::create");
    frame["max_in_flight"] = json!(1);
    client.observe_active(frame).await;

    let through = json!({ "activation": { "observer_id": "obs" } });
    let call = client
        .call_with("link::create", json!({}), through.clone())
        .await;
    middleware.invoked(MIDDLEWARE).await; // never answered
    assert_eq!(client.result(call).await["error"]["code"], "TIMEOUT");
    assert_eq!(waits_on(&t, &middleware).await, 0);
    let host = t.engine.worker_registry.get_worker(&middleware.worker_id);
    let depth = host.expect("connected").inflight_depth();
    assert_eq!(depth, None, "what the middleware does next is in no chain");
    assert_eq!(failure(&mut client, "obs").await, json!({ "TIMEOUT": 1 }));
    let call = client.call_with("link::create", json!({}), through).await;
    middleware.serve(MIDDLEWARE, json!("in time")).await;
    assert_eq!(client.result(call).await["result"], "in time");
}

/// The worker's own handler receives its events directly: a browser that
/// watches a function does not need its middleware to know the callback.
#[tokio::test]
async fn an_activation_of_the_observing_workers_own_function_skips_the_middleware() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let mut orders = host(&t, trusted, "orders", &["orders::create"]).await;
    let mut client = host(&t, t.port, "client", &["client::seen"]).await;
    client
        .observe_active(observer("own", "orders::create", "client::seen"))
        .await;
    // The engine's own functions skip it for direct calls too.
    client
        .observe_active(observer(
            "builtin",
            "orders::create",
            "engine::functions::list",
        ))
        .await;

    fire(&mut orders, json!({ "n": 1 })).await;
    let seen = client.serve("client::seen", Value::Null).await;
    assert_eq!(seen["data"]["input"], json!({ "n": 1 }));
    // Both ended: through the middleware, which never answers, neither would.
    for id in ["own", "builtin"] {
        let observers = &t.engine.observers;
        assert!(eventually(|| observers.in_flight(id) == Some((0, 0))).await);
        let info = info(&mut client, id).await;
        assert_eq!(info["fires"], 1, "{info}");
    }
    assert!(!middleware.has_seen(invokes(MIDDLEWARE)));
}

/// Of two clients of one listener, one hosts the target of the other's
/// observer: it is another worker's function, so the middleware sees it.
#[tokio::test]
async fn another_clients_function_is_not_the_observing_workers_own() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let mut orders = host(&t, trusted, "orders", &["orders::create"]).await;
    let mut other = host(&t, t.port, "other", &["client::other"]).await;
    let mut client = Client::connect(t.port, "client", true).await;
    client
        .observe_active(observer("obs", "orders::create", "client::other"))
        .await;

    fire(&mut orders, json!({})).await;
    let seen = middleware.invoked(MIDDLEWARE).await;
    assert_eq!(seen["data"]["function_id"], "client::other");
    assert!(!other.has_seen(invokes("client::other")));
}

/// A client that hosts the source chooses the payload of a call through its
/// observer and gets the answer: both through the middleware.
#[tokio::test]
async fn a_call_through_an_observer_goes_through_the_middleware() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let mut links = host(&t, trusted, "links", &["link::create"]).await;
    let mut client = host(&t, t.port, "client", &["client::tick"]).await;
    client
        .observe_active(observer("obs", "client::tick", "link::create"))
        .await;

    let through = json!({ "activation": { "observer_id": "obs" } });
    let call = client
        .call_with("link::create", json!({ "url": "a" }), through.clone())
        .await;
    let seen = middleware.invoked(MIDDLEWARE).await;
    assert_eq!(seen["data"]["function_id"], "link::create", "{seen}");
    assert_eq!(seen["data"]["payload"], json!({ "url": "a" }));
    assert_eq!(seen["activation"]["observer_id"], "obs");
    assert_eq!(seen["observe_depth"], 1);
    middleware.reply(&seen, json!("from the middleware")).await;
    assert_eq!(client.result(call).await["result"], "from the middleware");

    let call = client.call_with("link::create", json!({}), through).await;
    let seen = middleware.invoked(MIDDLEWARE).await;
    middleware
        .reply_error(&seen, "FORBIDDEN", "over the limit")
        .await;
    assert_eq!(client.result(call).await["error"]["code"], "FORBIDDEN");
    assert!(!links.has_seen(invokes("link::create")));
}

/// The middleware cannot tell a call through an observer from the same call
/// made directly: `action` included.
#[tokio::test]
async fn a_call_through_an_observer_gives_the_middleware_a_direct_calls_input() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let _links = host(&t, trusted, "links", &["link::create"]).await;
    let mut client = host(&t, t.port, "client", &["client::tick"]).await;
    client
        .observe_active(observer("obs", "client::tick", "link::create"))
        .await;

    for action in [Value::Null, json!({ "type": "void" })] {
        let payload = json!({ "url": "a" });
        client
            .call_with("link::create", payload.clone(), json!({ "action": action }))
            .await;
        let direct = middleware.serve(MIDDLEWARE, Value::Null).await;
        assert_eq!(direct["data"]["action"], action);
        client
            .call_with(
                "link::create",
                payload,
                json!({ "action": action, "activation": { "observer_id": "obs" } }),
            )
            .await;
        let through = middleware.serve(MIDDLEWARE, Value::Null).await;
        assert_eq!(through["data"], direct["data"]);
    }
}

/// The target and its middleware are those of the target's namespace.
#[tokio::test]
async fn a_target_in_another_namespace_goes_through_the_middleware_there() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut default_middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let mut acme = Client::open(trusted, "acme").await;
    acme.send(json!({
        "type": "invokefunction",
        "function_id": "engine::workers::register",
        "data": {
            "runtime": "test", "version": "0.25.0", "name": "acme",
            "namespace": "acme", "features": ["observe.v1"],
        },
        "action": { "type": "void" },
    }))
    .await;
    for function in [MIDDLEWARE, "link::create"] {
        acme.register_function(function).await;
        registered(&t.engine, "acme", function).await;
    }
    let mut orders = host(&t, trusted, "orders", &["orders::create"]).await;
    let mut client = host(&t, t.port, "client", &["client::tick"]).await;
    for (id, source) in [("obs", "orders::create"), ("tick", "client::tick")] {
        let mut frame = observer(id, source, "link::create");
        frame["target"]["namespace"] = json!("acme");
        client.observe_active(frame).await;
    }

    fire(&mut orders, json!({ "n": 1 })).await;
    let seen = acme.serve(MIDDLEWARE, Value::Null).await;
    assert_eq!(seen["data"]["function_id"], "link::create", "{seen}");
    assert_eq!(seen["data"]["namespace"], "acme");
    let through = json!({ "activation": { "observer_id": "tick" } });
    let call = client.call_with("link::create", json!({}), through).await;
    let seen = acme.serve(MIDDLEWARE, json!("acme's")).await;
    assert_eq!(seen["data"]["namespace"], "acme", "{seen}");
    assert_eq!(client.result(call).await["result"], "acme's");
    assert!(!acme.has_seen(invokes("link::create")));
    assert!(!default_middleware.has_seen(invokes(MIDDLEWARE)));
}

/// The middleware forwards with its own authority, so it never sees a call
/// of a target the client may not call: when the observer is created, and
/// when the target registers again without what granted it.
#[tokio::test]
async fn a_target_the_client_has_no_grant_for_never_reaches_the_middleware() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let mut vault = host(&t, trusted, "vault", &["vault::open"]).await;
    let mut orders = host(&t, trusted, "orders", &["orders::create"]).await;
    let mut client = host(&t, t.port, "client", &["client::tick"]).await;
    let refused = client
        .observe(observer("refused", "orders::create", "vault::open"))
        .await;
    assert_eq!(refused["error"]["code"], "FORBIDDEN", "{refused}");

    let read = |public: bool| {
        json!({
            "type": "registerfunction",
            "id": "vault::read",
            "metadata": { "public": public },
        })
    };
    vault.register_function_with(read(true)).await;
    registered(&t.engine, "default", "vault::read").await;
    for (id, source) in [("obs", "orders::create"), ("tick", "client::tick")] {
        client
            .observe_active(observer(id, source, "vault::read"))
            .await;
    }
    vault.register_function_with(read(false)).await;
    for id in ["obs", "tick"] {
        let error = client.state_becomes(id, "error").await;
        assert_eq!(error["reason"]["code"], "FORBIDDEN", "{error}");
    }
    assert_eq!(
        try_both(&mut orders, &mut client, "vault::read").await,
        "OBSERVER_NOT_ACTIVE"
    );
    assert_eq!(info(&mut client, "obs").await["fires"], 0);
    assert!(!middleware.has_seen(invokes(MIDDLEWARE)));
    assert!(!vault.has_seen(|f| f["type"] == "invokefunction"));
}

/// Only its host calls a private function: the middleware is no way around.
#[tokio::test]
async fn a_private_target_never_reaches_the_middleware() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut middleware = host(&t, trusted, "auth", &[MIDDLEWARE]).await;
    let mut links = host(&t, trusted, "links", &["link::create"]).await;
    let mut orders = host(&t, trusted, "orders", &["orders::create"]).await;
    let mut client = host(&t, t.port, "client", &["client::tick"]).await;
    for (id, source) in [("obs", "orders::create"), ("tick", "client::tick")] {
        client
            .observe_active(observer(id, source, "link::create"))
            .await;
    }
    links
        .register_function_with(json!({
            "type": "registerfunction",
            "id": "link::create",
            "private": true,
        }))
        .await;
    for id in ["obs", "tick"] {
        let error = client.state_becomes(id, "error").await;
        assert_eq!(error["reason"]["code"], "FORBIDDEN", "{error}");
    }
    let refused = client
        .observe(observer("late", "orders::create", "link::create"))
        .await;
    assert_eq!(refused["error"]["code"], "FORBIDDEN", "{refused}");
    assert_eq!(
        try_both(&mut orders, &mut client, "link::create").await,
        "OBSERVER_NOT_ACTIVE"
    );
    assert!(!middleware.has_seen(invokes(MIDDLEWARE)));
    assert!(!links.has_seen(invokes("link::create")));
}

#[tokio::test]
async fn a_call_through_an_observer_fails_while_the_middleware_is_not_registered() {
    let (t, trusted) = gated(ObserversConfig::default()).await;
    let mut links = host(&t, trusted, "links", &["link::create"]).await;
    let mut client = host(&t, t.port, "client", &["client::tick"]).await;
    client
        .observe_active(observer("obs", "client::tick", "link::create"))
        .await;

    let through = json!({ "activation": { "observer_id": "obs" } });
    let call = client.call_with("link::create", json!({}), through).await;
    assert_eq!(
        client.result(call).await["error"]["code"],
        "function_not_found"
    );
    assert!(!links.has_seen(invokes("link::create")));
}

/// An observer of the middleware itself: each activation runs the middleware
/// again, until `max_observe_depth` ends the chain.
#[tokio::test]
async fn an_observer_of_the_middleware_ends_at_the_loop_guard() {
    let t = spawn(Setup {
        observers: ObserversConfig {
            max_observe_depth: 2,
            ..ObserversConfig::default()
        },
        middleware_function_id: Some(MIDDLEWARE.to_string()),
        ..Setup::default()
    })
    .await;
    let trusted = unrestricted_listener(&t).await;
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    in_process(&t.engine, MIDDLEWARE, move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        Value::Null
    });
    let _links = host(&t, trusted, "links", &["link::create"]).await;
    let mut client = Client::connect(t.port, "client", true).await;
    client
        .observe_active(observer("obs", MIDDLEWARE, "link::create"))
        .await;

    let call = client.call("link::create", json!({})).await;
    client.result(call).await;
    // The call itself, then one run for each depth the guard admits.
    assert!(eventually(|| runs.load(Ordering::SeqCst) == 3).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(runs.load(Ordering::SeqCst), 3);
}
