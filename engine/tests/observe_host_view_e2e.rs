//! What a function's host reads from its observers' announcements
//! (decision 61), over real WebSockets: every `observeradded` and every observer a
//! `functionregistered` lists carries `fires_on` (`["success"]`, `["error"]` or
//! `["success", "error"]`), and a host that did not declare
//! `observe.capture` (a 0.25 host, and an rc host that declared `observe.v2`
//! only) also gets the legacy `on` it decides the outcomes that fire from.
//! Every view also says which worker observes, and relays the agent that
//! worker declares (decision 64).

mod observe_support;

use iii::observer::ObserversConfig;
use observe_support::{Client, Setup, TestEngine, connect_with, eventually, spawn, spawn_engine};
use serde_json::{Value, json};
use uuid::Uuid;

/// A host built on a new SDK: it reads `fires_on`.
const CAPTURE_HOST: &[&str] = &[
    "observe.v1",
    "observe.v2",
    "observe.capture",
    "local-dispatch.v1",
];
/// A host built on an rc SDK: `observe.v2`, no `observe.capture`.
const RC_HOST: &[&str] = &["observe.v1", "observe.v2", "local-dispatch.v1"];
/// A host built on a 0.25 SDK.
const V025_HOST: &[&str] = &["observe.v1", "local-dispatch.v1"];

/// One observer per outcome set: its id, `capture`, the `fires_on` it is
/// announced with and the legacy `on` a host without `observe.capture`
/// gets.
fn cases() -> Vec<(&'static str, Value, Value, Option<&'static str>)> {
    vec![
        (
            "obs-success",
            json!(["input", "output"]),
            json!(["success"]),
            None,
        ),
        (
            "obs-error",
            json!(["error"]),
            json!(["error"]),
            Some("error"),
        ),
        (
            "obs-complete",
            json!(["input", "error"]),
            json!(["success", "error"]),
            Some("complete"),
        ),
    ]
}

async fn function_registered(client: &mut Client, function_id: &str) -> Value {
    let id = function_id.to_string();
    client
        .expect("functionregistered", move |f| {
            f["type"] == "functionregistered" && f["id"] == id.as_str()
        })
        .await
}

async fn added(client: &mut Client, observer_id: &str) -> Value {
    let id = observer_id.to_string();
    client
        .expect("observeradded", move |f| {
            f["type"] == "observeradded" && f["observer"]["id"] == id.as_str()
        })
        .await
}

async fn ack(client: &mut Client, function_id: &str, observer_id: &str, revision: &Value) {
    client
        .send(json!({
            "type": "observerack",
            "function_id": function_id,
            "id": observer_id,
            "revision": revision,
        }))
        .await;
}

/// A host declaring `features` that acks by hand, with `orders::create`
/// registered and announced.
async fn orders_host(t: &TestEngine, name: &str, features: &[&str]) -> (Client, Value) {
    let mut host = connect_with(t, name, features).await;
    host.manual_acks();
    host.register_function("orders::create").await;
    let registered = function_registered(&mut host, "orders::create").await;
    (host, registered)
}

/// The views a host declaring `features` is announced the [`cases`] with:
/// each `observeradded`, then (after a new instance of the host takes the
/// function over) the `functionregistered` that lists them all.
async fn announced_views(features: &[&str]) -> (TestEngine, Client, Vec<Value>, Vec<Value>) {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = orders_host(&t, "orders", features).await;
    // The observing worker runs a current SDK (decision 60).
    let mut sink = connect_with(&t, "sink", CAPTURE_HOST).await;
    sink.register_function("sink::orders").await;
    observe_support::registered(&t.engine, "default", "sink::orders").await;

    let mut added_views = Vec::new();
    for (id, capture, _, _) in cases() {
        let frame = json!({
            "id": id,
            "source": { "function_id": "orders::create", "capture": capture },
            "target": { "function_id": "sink::orders" },
        });
        assert_eq!(sink.observe(frame).await["state"], "pending", "{id}");
        let added = added(&mut orders, id).await;
        ack(&mut orders, "orders::create", id, &added["revision"]).await;
        sink.state_becomes(id, "active").await;
        added_views.push(added["observer"].clone());
    }

    orders.disconnect().await;
    assert!(
        eventually(|| t
            .engine
            .functions
            .get("default", "orders::create")
            .is_none())
        .await
    );
    let (_orders, registered) = orders_host(&t, "orders-2", features).await;
    let listed = registered["observers"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("observers listed: {registered}"));
    (t, sink, added_views, listed)
}

/// Every view names the outcomes its observer fires on; `legacy` hosts also
/// get the `on` that says the same, and the others never get `on`.
fn assert_views(views: &[Value], legacy: bool, what: &str) {
    for (id, _, fires, on) in cases() {
        let view = views
            .iter()
            .find(|view| view["id"] == id)
            .unwrap_or_else(|| panic!("{what}: `{id}` not announced: {views:?}"));
        assert_eq!(view["fires_on"], fires, "{what}: `{id}` fires_on: {view}");
        assert!(
            view.get("fires").is_none(),
            "{what}: `{id}` no array under `fires`: {view}"
        );
        match (legacy, on) {
            (true, Some(on)) => assert_eq!(view["on"], on, "{what}: `{id}` on: {view}"),
            _ => assert!(
                view.get("on").is_none(),
                "{what}: `{id}` gets no `on`: {view}"
            ),
        }
    }
}

/// A host that declared `observe.capture` reads `fires`: it never gets the
/// legacy `on`, however its observers fire.
#[tokio::test]
async fn a_capture_host_gets_fires_and_never_the_legacy_on() {
    let (_t, _sink, added, listed) = announced_views(CAPTURE_HOST).await;
    assert_views(&added, false, "observeradded");
    assert_views(&listed, false, "functionregistered");
}

/// The rc-host bug: an rc SDK declares `observe.v2` but not
/// `observe.capture`, and decides the outcomes that fire from `on` alone.
/// Without `on`, its error-firing observer never saw a failure. It gets
/// `fires` and the legacy `on`: `error`, `complete`, none for success.
#[tokio::test]
async fn an_rc_host_that_declared_observe_v2_only_gets_the_legacy_on() {
    let (_t, _sink, added, listed) = announced_views(RC_HOST).await;
    let error = added.iter().find(|view| view["id"] == "obs-error").unwrap();
    assert_eq!(
        error["on"], "error",
        "an rc host decides firing from `on`: without it, `obs-error` fires on success: {error}"
    );
    assert_views(&added, true, "observeradded");
    assert_views(&listed, true, "functionregistered");
}

/// A 0.25 host (no `observe.v2`) gets the same as an rc host.
#[tokio::test]
async fn a_0_25_host_gets_fires_and_the_legacy_on() {
    let (_t, _sink, added, listed) = announced_views(V025_HOST).await;
    assert_views(&added, true, "observeradded");
    assert_views(&listed, true, "functionregistered");
}

/// Two hosts of different SDKs owning two functions each get the view their
/// own features call for, whatever the other declared.
#[tokio::test]
async fn each_host_gets_the_view_its_own_features_call_for() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut new_host = connect_with(&t, "new", CAPTURE_HOST).await;
    new_host.manual_acks();
    new_host.register_function("new::run").await;
    function_registered(&mut new_host, "new::run").await;
    let mut rc_host = connect_with(&t, "rc", RC_HOST).await;
    rc_host.manual_acks();
    rc_host.register_function("rc::run").await;
    function_registered(&mut rc_host, "rc::run").await;
    // The observing worker runs a current SDK (decision 60).
    let mut sink = connect_with(&t, "sink", CAPTURE_HOST).await;
    sink.register_function("sink::all").await;
    observe_support::registered(&t.engine, "default", "sink::all").await;

    for (host, function_id, legacy) in [
        (&mut new_host, "new::run", false),
        (&mut rc_host, "rc::run", true),
    ] {
        let id = format!("obs-{function_id}");
        let frame = json!({
            "id": id,
            "source": { "function_id": function_id, "capture": ["error"] },
            "target": { "function_id": "sink::all" },
        });
        assert_eq!(sink.observe(frame).await["state"], "pending");
        let view = added(host, &id).await["observer"].clone();
        assert_eq!(view["fires_on"], json!(["error"]), "{function_id}: {view}");
        assert!(view.get("fires").is_none(), "{function_id}: {view}");
        if legacy {
            assert_eq!(view["on"], "error", "{function_id}: {view}");
        } else {
            assert!(view.get("on").is_none(), "{function_id}: {view}");
        }
    }
}

/// `engine::observers::list` and `get` name the outcomes each observer
/// fires on next to its `capture`. `fires` there already counts the
/// observer's activations, so the outcomes are `fires_on`.
#[tokio::test]
async fn the_observer_listing_names_the_outcomes_each_observer_fires_on() {
    let (_t, mut sink, _, _) = announced_views(CAPTURE_HOST).await;
    let call = sink
        .call(
            "engine::observers::list",
            json!({ "function_id": "orders::create" }),
        )
        .await;
    let listed = sink.result(call).await["result"]["observers"].clone();
    let listed = listed.as_array().cloned().unwrap_or_default();
    assert_eq!(listed.len(), cases().len(), "{listed:?}");
    for (id, capture, fires, _) in cases() {
        let call = sink
            .call("engine::observers::get", json!({ "id": id }))
            .await;
        let info = sink.result(call).await["result"].clone();
        assert_eq!(info["fires_on"], fires, "`{id}`: {info}");
        assert_eq!(info["capture"], capture, "`{id}`: {info}");
        assert_eq!(info["fires"], 0, "the activation count stays: {info}");
        let in_list = listed.iter().find(|o| o["id"] == id).unwrap();
        assert_eq!(in_list["fires_on"], fires, "`{id}` listed: {in_list}");
    }
}

/// `observe` of `orders::create` under `id`, with `agent` when it is not
/// `null`.
fn observe_orders(id: &str, agent: Value) -> Value {
    let mut frame = json!({
        "id": id,
        "source": { "function_id": "orders::create" },
        "target": { "function_id": "sink::orders" },
    });
    if !agent.is_null() {
        frame["agent"] = agent;
    }
    frame
}

/// A worker `name` hosting `sink::orders` in `default`.
async fn sink(t: &TestEngine, name: &str) -> Client {
    let mut sink = connect_with(t, name, CAPTURE_HOST).await;
    sink.register_function("sink::orders").await;
    observe_support::registered(&t.engine, "default", "sink::orders").await;
    sink
}

async fn info(client: &mut Client, function_id: &str, input: Value) -> Value {
    let call = client.call(function_id, input).await;
    client.result(call).await["result"].clone()
}

/// The host learns who observes: the engine stamps the worker, and relays
/// the agent the worker declares as it is, `{}` included. It hears the same
/// from `functionregistered`, and `engine::observers::list` and `get` say
/// it too (decision 64).
#[tokio::test]
async fn the_host_learns_the_observing_worker_and_the_agent_it_declares() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = orders_host(&t, "orders", CAPTURE_HOST).await;
    let mut harness = sink(&t, "harness").await;
    // Another worker, in a namespace of its own.
    let mut jobs = Client::open(t.port, "jobs").await;
    jobs.send(json!({
        "type": "invokefunction", "function_id": "engine::workers::register",
        "data": { "runtime": "test", "name": "jobs", "namespace": "batch", "features": CAPTURE_HOST },
        "action": { "type": "void" },
    }))
    .await;

    let in_default =
        json!({ "worker_id": harness.worker_id, "worker_name": "harness", "namespace": "default" });
    let in_batch =
        json!({ "worker_id": jobs.worker_id, "worker_name": "jobs", "namespace": "batch" });
    let mut announced = Vec::new();
    for (id, agent, worker) in [
        ("obs-named", json!({ "id": "session-1" }), &in_default),
        ("obs-unnamed", json!({}), &in_default),
        ("obs-none", Value::Null, &in_default),
        ("obs-batch", Value::Null, &in_batch),
    ] {
        let observing = if worker == &in_batch {
            &mut jobs
        } else {
            &mut harness
        };
        assert_eq!(
            observing.observe(observe_orders(id, agent.clone())).await["state"],
            "pending"
        );
        let view = added(&mut orders, id).await["observer"].clone();
        assert_eq!(view["worker"], *worker, "{view}");
        assert_eq!(view.get("agent"), Some(&agent).filter(|a| !a.is_null()));
        announced.push(view);
    }

    let listed = info(&mut harness, "engine::observers::list", json!({})).await;
    for view in &announced {
        let id = &view["id"];
        let one = info(&mut harness, "engine::observers::get", json!({ "id": id })).await;
        let in_list = listed["observers"]
            .as_array()
            .and_then(|all| all.iter().find(|o| o["id"] == *id))
            .unwrap_or_else(|| panic!("{id} listed: {listed}"));
        for info in [&one, in_list] {
            assert_eq!(info["worker"], view["worker"], "{info}");
            assert_eq!(info.get("agent"), view.get("agent"), "{info}");
        }
    }

    // Registered again, the function lists them as they were announced.
    orders.register_function("orders::create").await;
    let registered = function_registered(&mut orders, "orders::create").await;
    assert_eq!(registered["observers"], json!(announced));
}

/// The agent is part of what a replay must repeat: another one, one more or
/// one less is another observer under the id.
#[tokio::test]
async fn a_replay_with_another_agent_is_a_conflict() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (_orders, _) = orders_host(&t, "orders", CAPTURE_HOST).await;
    let mut harness = sink(&t, "harness").await;
    for (id, agent, others) in [
        (
            "obs-agent",
            json!({ "id": "session-1" }),
            [json!({ "id": "session-2" }), json!({}), Value::Null],
        ),
        (
            "obs-none",
            Value::Null,
            [json!({ "id": "session-1" }), json!({}), json!({ "id": "" })],
        ),
    ] {
        for _ in 0..2 {
            let answer = harness.observe(observe_orders(id, agent.clone())).await;
            assert_eq!(answer["state"], "pending", "{id}: {answer}");
        }
        for other in others {
            let answer = harness.observe(observe_orders(id, other.clone())).await;
            assert_eq!(
                answer["error"]["code"], "OBSERVER_ID_CONFLICT",
                "{id} replayed with {other}: {answer}"
            );
        }
    }
}

/// The worker `harness` observes `orders::create` as `obs`, for an agent, and
/// leaves once the observer is active: the view `orders` had of it, and what
/// `harness` presents to come back.
async fn observed_then_left(t: &TestEngine, orders: &mut Client) -> (Value, (Uuid, String)) {
    let mut harness = sink(t, "harness").await;
    harness
        .observe(observe_orders("obs", json!({ "id": "session-1" })))
        .await;
    let first = added(orders, "obs").await;
    ack(orders, "orders::create", "obs", &first["revision"]).await;
    harness.state_becomes("obs", "active").await;
    let previous = (harness.worker_id, harness.reattach_token.clone());
    harness.disconnect().await;
    orders
        .expect("observerremoved", |f| f["type"] == "observerremoved")
        .await;
    (first["observer"].clone(), previous)
}

/// An observer whose worker comes back is announced again with that worker's
/// new connection id, and with the agent it had.
#[tokio::test]
async fn a_reattach_announces_the_new_worker_id_and_the_same_agent() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = orders_host(&t, "orders", CAPTURE_HOST).await;
    let (first, previous) = observed_then_left(&t, &mut orders).await;
    let mut back = Client::connect_with(t.port, "harness", true, Some(previous.clone())).await;
    back.register_function("sink::orders").await;
    let again = added(&mut orders, "obs").await;
    let mut expected = first;
    expected["worker"]["worker_id"] = json!(back.worker_id);
    assert_ne!(previous.0, back.worker_id);
    assert_eq!(again["observer"], expected);
}

/// A worker that comes back under another name, and in another namespace, is
/// announced as the worker it is now: another live worker may hold the pair it
/// left.
#[tokio::test]
async fn a_reattach_under_another_name_announces_that_name() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = orders_host(&t, "orders", CAPTURE_HOST).await;
    let (_, previous) = observed_then_left(&t, &mut orders).await;
    // The target stays in `default`, which the worker leaves.
    orders.register_function("sink::orders").await;
    let mut back = Client::open(t.port, "renamed").await;
    back.send(json!({
        "type": "reattach",
        "previous_worker_id": previous.0.to_string(),
        "reattach_token": previous.1,
    }))
    .await;
    back.send(json!({
        "type": "invokefunction", "function_id": "engine::workers::register",
        "data": { "runtime": "test", "name": "renamed", "namespace": "batch", "features": CAPTURE_HOST },
        "action": { "type": "void" },
    }))
    .await;
    let again = added(&mut orders, "obs").await;
    let worker =
        json!({ "worker_id": back.worker_id, "worker_name": "renamed", "namespace": "batch" });
    assert_eq!(again["observer"]["worker"], worker, "{again}");
    let one = info(&mut back, "engine::observers::get", json!({ "id": "obs" })).await;
    assert_eq!(one["worker"], worker, "{one}");
}

/// An engine whose grace timer fixes the namespace of a connection that does
/// not register soon.
async fn spawn_with_a_short_grace() -> TestEngine {
    spawn(Setup {
        namespace_grace_ms: Some(200),
        ..Setup::default()
    })
    .await
}

/// A worker that comes back and declares no name before the grace timer fixes
/// its namespace is announced under the name it had. A registration that
/// declares no name leaves it, one that declares a name changes it, and the
/// host is told of neither.
#[tokio::test]
async fn a_reattach_with_no_name_yet_keeps_the_name_it_had() {
    let t = spawn_with_a_short_grace().await;
    let (mut orders, _) = orders_host(&t, "orders", CAPTURE_HOST).await;
    let (_, previous) = observed_then_left(&t, &mut orders).await;
    let mut back = Client::open(t.port, "harness").await;
    back.send(json!({
        "type": "reattach",
        "previous_worker_id": previous.0.to_string(),
        "reattach_token": previous.1,
    }))
    .await;
    back.register_function("sink::orders").await;
    let again = added(&mut orders, "obs").await;
    let named = |name: &str| json!({ "worker_id": back.worker_id, "worker_name": name, "namespace": "default" });
    let (harness, jobs) = (named("harness"), named("jobs"));
    assert_eq!(again["observer"]["worker"], harness, "{again}");

    orders.discard_received();
    for (registration, worker) in [
        (json!({ "runtime": "test" }), harness),
        (json!({ "runtime": "test", "name": "jobs" }), jobs),
    ] {
        let answer = info(&mut back, "engine::workers::register", registration).await;
        assert_eq!(answer, json!({ "success": true }));
        let one = info(&mut back, "engine::observers::get", json!({ "id": "obs" })).await;
        assert_eq!(one["worker"], worker, "{one}");
    }
    // The answer to a call of its own comes after what it was sent before.
    info(&mut orders, "engine::observers::list", json!({})).await;
    assert!(!orders.has_seen(|f| f["type"] == "observeradded" || f["type"] == "observerremoved"));
}

/// A worker that registers after it observed, the grace timer having fixed
/// its namespace, is the one its observers name: to the host that comes later,
/// and in `engine::observers::get`.
#[tokio::test]
async fn a_registration_after_observe_names_the_worker() {
    let t = spawn_with_a_short_grace().await;
    let mut jobs = Client::open(t.port, "jobs").await;
    jobs.register_function("sink::orders").await;
    let answer = jobs.observe(observe_orders("obs", Value::Null)).await;
    assert_eq!(answer["state"], "pending", "{answer}");
    let get = json!({ "id": "obs" });
    let one = info(&mut jobs, "engine::observers::get", get.clone()).await;
    let mut worker = json!({ "worker_id": jobs.worker_id, "namespace": "default" });
    assert_eq!(one["worker"], worker, "{one}");

    let registration = json!({ "runtime": "test", "name": "jobs", "features": CAPTURE_HOST });
    let answer = info(&mut jobs, "engine::workers::register", registration).await;
    assert_eq!(answer, json!({ "success": true }));
    worker["worker_name"] = json!("jobs");
    let one = info(&mut jobs, "engine::observers::get", get).await;
    assert_eq!(one["worker"], worker, "{one}");
    let (_orders, registered) = orders_host(&t, "orders", CAPTURE_HOST).await;
    assert_eq!(registered["observers"][0]["worker"], worker, "{registered}");
}

/// An empty `agent.id` is no `id`: `{ "id": "" }` and `{}` are the same mark,
/// stored, relayed and replayed as `{}`.
#[tokio::test]
async fn an_empty_agent_id_counts_as_none() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = orders_host(&t, "orders", CAPTURE_HOST).await;
    let mut harness = sink(&t, "harness").await;
    for (id, first, replay) in [
        ("obs-empty", json!({ "id": "" }), json!({})),
        ("obs-none", json!({}), json!({ "id": "" })),
    ] {
        harness.observe(observe_orders(id, first)).await;
        let view = added(&mut orders, id).await["observer"].clone();
        assert_eq!(view["agent"], json!({}), "{view}");
        let one = info(&mut harness, "engine::observers::get", json!({ "id": id })).await;
        assert_eq!(one["agent"], json!({}), "{one}");
        let answer = harness.observe(observe_orders(id, replay)).await;
        assert_eq!(answer["state"], "pending", "{answer}");
    }
}

/// An `agent` that is not an object, or whose `id` is not a string or is
/// longer than an observer id may be, is refused, and nothing is stored.
#[tokio::test]
async fn a_malformed_or_overlong_agent_is_refused() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (_orders, _) = orders_host(&t, "orders", CAPTURE_HOST).await;
    let mut harness = sink(&t, "harness").await;
    for agent in [
        json!("session-1"),
        json!(true),
        json!([]),
        json!(["session-1"]),
        json!({ "id": 7 }),
        json!({ "id": "x".repeat(129) }),
        // Bytes, not characters.
        json!({ "id": "é".repeat(65) }),
    ] {
        let answer = harness.observe(observe_orders("obs", agent.clone())).await;
        assert_eq!(answer["state"], "error", "{agent}: {answer}");
        assert_eq!(answer["error"]["code"], "INVALID_ARGS", "{agent}: {answer}");
    }
    assert!(t.engine.observers.is_empty());

    let longest = json!({ "id": "x".repeat(128) });
    let answer = harness.observe(observe_orders("obs", longest)).await;
    assert_eq!(answer["state"], "pending", "{answer}");
}
