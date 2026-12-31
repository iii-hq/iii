//! Host sync and host reports (protocol.md §2.3, §3.3–§3.5; v2 §4.6, §6), over
//! real WebSockets: `functionregistered`, `observeradded` / `observerremoved`
//! with per-function revisions, `observerack` gating `active`,
//! `invocationsobserved`, calls through an observer, private functions and
//! `localinvocationstats`.
//!
//! The owners here ack by hand ([`Client::manual_acks`]), so every test
//! controls when (and whether) an observer goes `active`.

mod observe_support;

use iii::observer::ObserversConfig;
use iii::protocol::ObserverState;
use observe_support::{
    Client, OBSERVE_CAPTURE, OBSERVE_V1, OBSERVE_V2, Setup, TestEngine, connect, connect_with,
    eventually, in_process, registered, spawn, spawn_engine, spawn_engine_with,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// An `observe.v1` owner that acks by hand, hosting `functions`. Returns it
/// with each function's `functionregistered`.
async fn owner(t: &TestEngine, name: &str, functions: &[&str]) -> (Client, Vec<Value>) {
    let mut client = connect(t, name, true).await;
    client.manual_acks();
    let mut announced = Vec::new();
    for function in functions {
        client.register_function(function).await;
        announced.push(function_registered(&mut client, function).await);
    }
    (client, announced)
}

/// A host for `functions` that acks like an accepting SDK.
async fn host(t: &TestEngine, name: &str, functions: &[&str]) -> Client {
    host_with(t, name, OBSERVE_V1, functions).await
}

/// As [`host`], declaring `features`.
async fn host_with(t: &TestEngine, name: &str, features: &[&str], functions: &[&str]) -> Client {
    let mut client = connect_with(t, name, features).await;
    for function in functions {
        client.register_function(function).await;
    }
    for function in functions {
        registered(&t.engine, "default", function).await;
    }
    client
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

async fn removed(client: &mut Client, observer_id: &str) -> Value {
    let id = observer_id.to_string();
    client
        .expect("observerremoved", move |f| {
            f["type"] == "observerremoved" && f["id"] == id.as_str()
        })
        .await
}

fn is_removal(frame: &Value) -> bool {
    frame["type"] == "observerremoved"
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

async fn reject(
    client: &mut Client,
    function_id: &str,
    observer_id: &str,
    revision: &Value,
    code: &str,
) {
    client
        .send(json!({
            "type": "observerack",
            "function_id": function_id,
            "id": observer_id,
            "revision": revision,
            "error": { "code": code, "message": "rejected by the test owner" },
        }))
        .await;
}

/// `engine::observers::get` through `client`. The engine handles a
/// connection's frames in order, so the answer also means every frame
/// `client` sent before it (acks, reports) has been applied.
async fn get(client: &mut Client, id: &str) -> Value {
    let call = client
        .call("engine::observers::get", json!({ "id": id }))
        .await;
    client.result(call).await["result"].clone()
}

fn observer(id: &str, source: Value, target: &str) -> Value {
    json!({ "id": id, "source": source, "target": { "function_id": target } })
}

fn item(function_id: &str, matched: &[&str], status: &str) -> Value {
    json!({
        "function_id": function_id,
        "invocation_id": Uuid::new_v4().to_string(),
        "matched": matched,
        "status": status,
        "input": { "n": 1 },
        "output": { "ok": true },
        "started_at_ms": 1_760_350_000_000u64,
        "duration_ms": 0.25,
    })
}

fn report(items: Vec<Value>) -> Value {
    json!({ "type": "invocationsobserved", "items": items })
}

fn state(t: &TestEngine, id: &str) -> Option<ObserverState> {
    t.engine.observers.get(id).map(|o| o.state())
}

/// An observer of `function_id` from `watcher`, acked by `owner`: active.
async fn acked_observer(
    owner: &mut Client,
    watcher: &mut Client,
    frame: Value,
    function_id: &str,
) -> Value {
    let id = frame["id"].as_str().unwrap().to_string();
    assert_eq!(watcher.observe(frame).await["state"], "pending");
    let added = added(owner, &id).await;
    ack(owner, function_id, &id, &added["revision"]).await;
    watcher.state_becomes(&id, "active").await;
    added
}

/// A host's report of a local call carries the parts its observers'
/// `capture` names (as announced). The part `deliver` hands the target is
/// announced among them, so the reported call delivers it whatever the
/// observer captures for an envelope.
#[tokio::test]
async fn the_announced_capture_names_the_part_the_target_receives() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    for (id, capture, announced) in [
        (
            "obs-output",
            json!(["input", "output"]),
            json!(["input", "output"]),
        ),
        ("obs-input", json!(["input"]), json!(["input"])),
        (
            "obs-errors",
            json!(["caller", "error"]),
            json!(["error", "caller"]),
        ),
    ] {
        let frame = observer(
            id,
            json!({ "function_id": "orders::create", "capture": capture }),
            "sink::orders",
        );
        assert_eq!(sink.observe(frame).await["state"], "pending");
        let added = added(&mut orders, id).await;
        assert_eq!(added["observer"]["capture"], announced, "{id}: {added}");
        ack(&mut orders, "orders::create", id, &added["revision"]).await;
        sink.state_becomes(id, "active").await;
    }
    let announced = |frame: &Value, id: &str| {
        frame["observers"]
            .as_array()
            .and_then(|observers| observers.iter().find(|o| o["id"] == id))
            .map(|o| o["capture"].clone())
    };

    // A report that carries what `obs-output` asked for, as announced.
    let mut reported = item("orders::create", &["obs-output"], "success");
    reported.as_object_mut().unwrap().remove("input");
    orders.send(report(vec![reported])).await;
    let activation = sink.invoked("sink::orders").await;
    assert_eq!(
        activation["data"]["output"],
        json!({ "ok": true }),
        "{activation}"
    );
    sink.reply(&activation, Value::Null).await;

    // A new registration announces the same.
    orders.disconnect().await;
    assert!(
        eventually(|| t
            .engine
            .functions
            .get("default", "orders::create")
            .is_none())
        .await
    );
    let (_orders, registrations) = owner(&t, "orders-2", &["orders::create"]).await;
    assert_eq!(
        announced(&registrations[0], "obs-output"),
        Some(json!(["input", "output"])),
        "{}",
        registrations[0]
    );
    assert_eq!(
        announced(&registrations[0], "obs-errors"),
        Some(json!(["error", "caller"]))
    );
}

#[tokio::test]
async fn an_observer_waits_for_its_owners_ack() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, announced) = owner(&t, "orders", &["orders::create"]).await;
    assert_eq!(announced[0]["namespace"], "default");
    assert_eq!(
        announced[0]["revision"], 1,
        "a new revision per announcement"
    );
    assert_eq!(announced[0]["local_dispatch"], true);
    assert_eq!(announced[0]["observers"], json!([]));
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    let mut checkout = connect(&t, "checkout", true).await;

    let mut frame = observer(
        "obs-gated",
        json!({ "function_id": "orders::create", "filters": { "input.n": { "$gt": 1 } } }),
        "sink::orders",
    );
    frame["metadata"] = json!({ "secret": "for the target only" });
    let result = sink.observe(frame).await;
    assert_eq!(result["state"], "pending", "{result}");

    let added = added(&mut orders, "obs-gated").await;
    assert_eq!(added["function_id"], "orders::create");
    assert_eq!(added["namespace"], "default");
    assert_eq!(added["revision"], 2);
    let view = &added["observer"];
    assert_eq!(view["target"], "sink::orders");
    assert_eq!(
        view["filters"],
        json!({ "$and": [{ "input.n": { "$gt": 1 } }] })
    );
    assert_eq!(view["args"], json!({}));
    assert_eq!(
        view["capture"],
        json!(["input", "output", "caller"]),
        "decision 62: the default captures no metadata"
    );
    for key in [
        "metadata",
        "on",
        "deliver",
        "agent",
        "max_in_flight",
        "legacy",
    ] {
        assert!(
            view.get(key).is_none(),
            "`{key}` is not the owner's business, or nobody set it: {view}"
        );
    }
    assert_eq!(
        view["worker"]["worker_name"], "sink",
        "decision 64: the owner reads who observes: {view}"
    );

    // Not acked: a routed call is not evaluated, and a report naming the
    // observer is dropped.
    assert!(
        t.engine
            .observers
            .watch("default", "orders::create")
            .is_none()
    );
    let call = checkout.call("orders::create", json!({ "n": 2 })).await;
    orders.serve("orders::create", json!({})).await;
    checkout.result(call).await;
    orders
        .send(report(vec![item(
            "orders::create",
            &["obs-gated"],
            "success",
        )]))
        .await;
    let info = get(&mut orders, "obs-gated").await;
    assert_eq!(info["state"], "pending");
    assert_eq!(info["fires"], 0);
    assert_eq!(info["dropped"]["INACTIVE"], 1, "{info}");

    ack(
        &mut orders,
        "orders::create",
        "obs-gated",
        &added["revision"],
    )
    .await;
    sink.state_becomes("obs-gated", "active").await;

    let call = checkout.call("orders::create", json!({ "n": 3 })).await;
    orders.serve("orders::create", json!({})).await;
    checkout.result(call).await;
    let activation = sink.invoked("sink::orders").await;
    assert_eq!(
        activation["data"]["input"]["n"], 3,
        "the first activation is after the ack"
    );
    assert_eq!(
        activation["metadata"],
        json!({ "secret": "for the target only" })
    );
    sink.reply(&activation, Value::Null).await;
}

#[tokio::test]
async fn an_owner_rejection_fails_the_observer_with_its_code() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;

    sink.observe(observer(
        "obs-refused",
        json!({ "function_id": "orders::create" }),
        "sink::orders",
    ))
    .await;
    let added_frame = added(&mut orders, "obs-refused").await;
    reject(
        &mut orders,
        "orders::create",
        "obs-refused",
        &added_frame["revision"],
        "UNSUPPORTED_FILTER",
    )
    .await;
    let error = sink.state_becomes("obs-refused", "error").await;
    assert_eq!(
        error["reason"]["code"], "UNSUPPORTED_FILTER",
        "the owner's code"
    );
    assert!(
        t.engine
            .observers
            .watch("default", "orders::create")
            .is_none()
    );

    // The owner never added it, so it hears no removal: the next add is
    // the next revision.
    sink.observe(observer(
        "obs-next",
        json!({ "function_id": "orders::create" }),
        "sink::orders",
    ))
    .await;
    let next = added(&mut orders, "obs-next").await;
    assert_eq!(next["revision"], 3);
    assert!(!orders.has_seen(is_removal));
}

#[tokio::test]
async fn a_late_rejection_fails_the_observer_and_removes_it() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    let frame = observer(
        "obs-late",
        json!({ "function_id": "orders::create" }),
        "sink::orders",
    );
    let added = acked_observer(&mut orders, &mut sink, frame, "orders::create").await;

    reject(
        &mut orders,
        "orders::create",
        "obs-late",
        &added["revision"],
        "ARGS_NO_LONGER_VALID",
    )
    .await;
    let error = sink.state_becomes("obs-late", "error").await;
    assert_eq!(error["reason"]["code"], "ARGS_NO_LONGER_VALID");
    let removal = removed(&mut orders, "obs-late").await;
    assert_eq!(removal["revision"], 3);
    assert_eq!(removal["function_id"], "orders::create");
    assert!(
        t.engine
            .observers
            .watch("default", "orders::create")
            .is_none()
    );
}

#[tokio::test]
async fn an_owner_that_never_acks_times_out() {
    let t = spawn_engine(ObserversConfig {
        owner_ack_timeout_ms: 100,
        ..ObserversConfig::default()
    })
    .await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    sink.observe(observer(
        "obs-unacked",
        json!({ "function_id": "orders::create" }),
        "sink::orders",
    ))
    .await;
    added(&mut orders, "obs-unacked").await;

    let error = sink.state_becomes("obs-unacked", "error").await;
    assert_eq!(error["reason"]["code"], "OWNER_TIMEOUT");
    let removal = removed(&mut orders, "obs-unacked").await;
    assert_eq!(removal["revision"], 3, "told about it, so told it is gone");
}

/// An SDK runs one function's observer hooks one at a time, in announcement
/// order (v2 §4.3), so an observer's ack timeout counts from when its owner
/// moved on to it, not from the announcement: observers announced together
/// whose hooks each stay under the timeout are accepted though the hooks take
/// longer than it in total. A hook that runs past the timeout still fails.
#[tokio::test]
async fn the_ack_timeout_counts_from_when_the_owner_moves_on_to_the_observer() {
    let timeout = std::time::Duration::from_millis(1_000);
    let hook = std::time::Duration::from_millis(600);
    let t = spawn_engine(ObserversConfig {
        owner_ack_timeout_ms: timeout.as_millis() as u64,
        ..ObserversConfig::default()
    })
    .await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    let ids = ["a", "b", "c", "d"];
    for id in ids {
        let result = sink
            .observe(observer(
                id,
                json!({ "function_id": "orders::create" }),
                "sink::orders",
            ))
            .await;
        assert_eq!(result["state"], "pending", "{result}");
    }

    // The function's host arrives: all four in one announcement.
    let (mut orders, announced) = owner(&t, "orders", &["orders::create"]).await;
    let listed: Vec<&str> = announced[0]["observers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ids);
    let revision = announced[0]["revision"].clone();

    let mut moved_on = std::time::Instant::now();
    for id in ["a", "b", "c"] {
        tokio::time::sleep(hook).await;
        ack(&mut orders, "orders::create", id, &revision).await;
        moved_on = std::time::Instant::now();
        sink.state_becomes(id, "active").await;
    }
    assert!(
        hook * 3 > timeout,
        "the hooks took longer than the timeout in total"
    );

    // `d`'s hooks start once `c` was acked, and never end.
    let error = sink.state_becomes("d", "error").await;
    assert_eq!(error["reason"]["code"], "OWNER_TIMEOUT", "{error}");
    assert!(
        moved_on.elapsed() >= timeout,
        "timed out {:?} after its hooks started",
        moved_on.elapsed()
    );
    for id in ["a", "b", "c"] {
        assert_eq!(state(&t, id), Some(ObserverState::Active), "{id}");
    }
}

/// An observer disposed before its owner answered may still have its hooks
/// running: the SDK moves on to the next observer when they end, a full
/// timeout later at the latest, so the next observer's ack timeout counts
/// from then.
#[tokio::test]
async fn an_observer_disposed_mid_hook_holds_the_next_ones_clock() {
    let timeout = std::time::Duration::from_millis(1_000);
    let t = spawn_engine(ObserversConfig {
        owner_ack_timeout_ms: timeout.as_millis() as u64,
        ..ObserversConfig::default()
    })
    .await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    for id in ["first", "second"] {
        sink.observe(observer(
            id,
            json!({ "function_id": "orders::create" }),
            "sink::orders",
        ))
        .await;
    }
    let (mut orders, announced) = owner(&t, "orders", &["orders::create"]).await;
    let revision = announced[0]["revision"].clone();
    let started = std::time::Instant::now();

    // `first`'s hooks are running when its observer goes.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    sink.send(json!({ "type": "unobserve", "id": "first" }))
        .await;
    removed(&mut orders, "first").await;
    // They end at 800 ms; `second`'s take 700 ms more, past the timeout
    // from the announcement but within it from when `first` went.
    tokio::time::sleep(std::time::Duration::from_millis(1_500).saturating_sub(started.elapsed()))
        .await;
    ack(&mut orders, "orders::create", "second", &revision).await;
    sink.state_becomes("second", "active").await;
}

#[tokio::test]
async fn revisions_increase_by_one_per_add_and_remove() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, announced) = owner(&t, "orders", &["orders::create"]).await;
    assert_eq!(announced[0]["revision"], 1);
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    let source = json!({ "function_id": "orders::create" });

    let a = acked_observer(
        &mut orders,
        &mut sink,
        observer("a", source.clone(), "sink::orders"),
        "orders::create",
    )
    .await;
    let b = acked_observer(
        &mut orders,
        &mut sink,
        observer("b", source.clone(), "sink::orders"),
        "orders::create",
    )
    .await;
    assert_eq!(
        (a["revision"].clone(), b["revision"].clone()),
        (json!(2), json!(3))
    );

    sink.send(json!({ "type": "unobserve", "id": "a" })).await;
    assert_eq!(removed(&mut orders, "a").await["revision"], 4);
    let call = sink
        .call("engine::observers::dispose", json!({ "id": "b" }))
        .await;
    assert_eq!(sink.result(call).await["result"]["disposed"], true);
    assert_eq!(removed(&mut orders, "b").await["revision"], 5);

    // An ack for an older announcement does not count.
    sink.observe(observer("c", source, "sink::orders")).await;
    let c = added(&mut orders, "c").await;
    assert_eq!(c["revision"], 6);
    ack(&mut orders, "orders::create", "c", &json!(4)).await;
    assert_eq!(
        get(&mut orders, "c").await["state"],
        "pending",
        "stale ack ignored"
    );
    ack(&mut orders, "orders::create", "c", &c["revision"]).await;
    sink.state_becomes("c", "active").await;
}

#[tokio::test]
async fn an_owner_coming_back_gets_the_set_again_and_acks_it() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    let mut checkout = connect(&t, "checkout", true).await;
    let frame = observer(
        "obs-kept",
        json!({ "function_id": "orders::create", "capture": ["input"] }),
        "sink::orders",
    );
    acked_observer(&mut orders, &mut sink, frame, "orders::create").await;

    orders.disconnect().await;
    let pending = sink.state_becomes("obs-kept", "pending").await;
    assert_eq!(pending["reason"]["code"], "OWNER_UNAVAILABLE");

    let (mut orders, announced) = owner(&t, "orders-2", &["orders::create"]).await;
    let set = &announced[0];
    assert_eq!(set["observers"].as_array().unwrap().len(), 1, "{set}");
    assert_eq!(set["observers"][0]["id"], "obs-kept");
    assert_eq!(set["observers"][0]["capture"], json!(["input"]));
    assert_eq!(set["revision"], 3, "revisions continue for the function");
    assert_eq!(
        state(&t, "obs-kept"),
        Some(ObserverState::Pending),
        "the new owner has not acked it yet"
    );

    ack(&mut orders, "orders::create", "obs-kept", &set["revision"]).await;
    sink.state_becomes("obs-kept", "active").await;
    let call = checkout.call("orders::create", json!({ "n": 1 })).await;
    orders.serve("orders::create", json!({})).await;
    checkout.result(call).await;
    let activation = sink.invoked("sink::orders").await;
    sink.reply(&activation, Value::Null).await;
}

/// A second instance (v2 §7): its registration conflicts while the host is
/// connected; registered again once the host left, it gets the function's
/// current observers in `functionregistered`, acks them, and they are
/// active again.
#[tokio::test]
async fn a_second_instance_takes_over_the_functions_observers_once_its_host_left() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut cron = observe_support::connect_v2(&t, "cron").await;
    cron.register_function_with(json!({
        "type": "registerfunction",
        "id": "cron::on-tick",
        "args_format": {
            "type": "object",
            "required": ["expression"],
            "properties": { "expression": { "type": "string" } }
        },
        "private": true
    }))
    .await;
    registered(&t.engine, "default", "cron::on-tick").await;
    let mut sink = host(&t, "sink", &["sink::ticks"]).await;
    sink.observe_active(observer(
        "nightly",
        json!({ "function_id": "cron::on-tick", "args": { "expression": "0 0 * * *" } }),
        "sink::ticks",
    ))
    .await;

    let mut second = observe_support::connect_v2(&t, "cron-2").await;
    second.manual_acks();
    second.register_function("cron::on-tick").await;
    let conflict = second
        .expect("registrationrejected", |f| {
            f["type"] == "registrationrejected"
        })
        .await;
    assert_eq!(conflict["code"], "FUNCTION_NAMESPACE_CONFLICT");

    cron.disconnect().await;
    let pending = sink.state_becomes("nightly", "pending").await;
    assert_eq!(pending["reason"]["code"], "OWNER_UNAVAILABLE");

    second
        .register_function_with(json!({
            "type": "registerfunction",
            "id": "cron::on-tick",
            "args_format": { "type": "object" },
            "private": true
        }))
        .await;
    let set = function_registered(&mut second, "cron::on-tick").await;
    assert_eq!(set["observers"].as_array().unwrap().len(), 1, "{set}");
    assert_eq!(set["observers"][0]["id"], "nightly");
    assert_eq!(
        set["observers"][0]["args"],
        json!({ "expression": "0 0 * * *" })
    );
    ack(&mut second, "cron::on-tick", "nightly", &set["revision"]).await;
    sink.state_becomes("nightly", "active").await;

    // The second instance hosts the function now: its calls reach the observer.
    second
        .send(report(vec![item("cron::on-tick", &["nightly"], "success")]))
        .await;
    let activation = sink.invoked("sink::ticks").await;
    assert_eq!(activation["data"]["observer_id"], "nightly");
    sink.reply(&activation, Value::Null).await;
}

#[tokio::test]
async fn a_report_from_a_connection_that_does_not_own_the_function_is_dropped() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    let frame = observer(
        "obs-owned",
        json!({ "function_id": "orders::create" }),
        "sink::orders",
    );
    acked_observer(&mut orders, &mut sink, frame, "orders::create").await;

    let mut intruder = connect(&t, "intruder", true).await;
    intruder
        .send(report(vec![item(
            "orders::create",
            &["obs-owned"],
            "success",
        )]))
        .await;
    let info = get(&mut intruder, "obs-owned").await;
    assert_eq!(info["dropped"]["REPORTER_NOT_OWNER"], 1, "{info}");
    assert_eq!(info["fires"], 0);
}

#[tokio::test]
async fn one_report_item_activates_every_observer_it_matched() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::a", "sink::b"]).await;
    let source = json!({ "function_id": "orders::create" });
    acked_observer(
        &mut orders,
        &mut sink,
        observer("a", source.clone(), "sink::a"),
        "orders::create",
    )
    .await;
    acked_observer(
        &mut orders,
        &mut sink,
        observer("b", source, "sink::b"),
        "orders::create",
    )
    .await;

    let mut coalesced = item(
        "orders::create",
        &["a", "b", "a", "not-an-observer"],
        "success",
    );
    coalesced["caller"] = json!({
        "worker_name": "forged",
        "function_id": "orders::local-caller",
        "invocation_id": "inv-local",
    });
    coalesced["observe_depth"] = json!(1);
    coalesced["metadata"] = json!({ "session": "s-1" });
    let invocation_id = coalesced["invocation_id"].clone();
    let mut no_id = item("orders::create", &["a"], "success");
    no_id.as_object_mut().unwrap().remove("invocation_id");
    orders
        .send(report(vec![
            no_id,
            item("orders::create", &["a"], "paused"),
            coalesced,
        ]))
        .await;

    // The bad items are dropped alone; the good one fires each observer once.
    assert_eq!(get(&mut orders, "a").await["fires"], 1);
    assert_eq!(get(&mut orders, "b").await["fires"], 1);

    let activation = sink.invoked("sink::a").await;
    let envelope = &activation["data"];
    assert_eq!(envelope["invocation_id"], invocation_id);
    assert_eq!(envelope["function_id"], "orders::create");
    assert_eq!(envelope["input"], json!({ "n": 1 }));
    assert_eq!(envelope["output"], json!({ "ok": true }));
    assert_eq!(
        envelope["caller"]["worker_name"], "orders",
        "stamped from the reporter"
    );
    assert_eq!(
        envelope["caller"]["worker_id"],
        orders.worker_id.to_string()
    );
    assert_eq!(envelope["caller"]["function_id"], "orders::local-caller");
    assert_eq!(activation["observe_depth"], 2, "the item's depth + 1");
    assert_eq!(activation["caller"]["function_id"], "orders::create");
    assert_eq!(activation["caller"]["invocation_id"], invocation_id);
    assert_eq!(activation["activation"]["observer_id"], "a");
    sink.reply(&activation, Value::Null).await;
    let other = sink.invoked("sink::b").await;
    assert_eq!(other["data"]["invocation_id"], invocation_id);
    sink.reply(&other, Value::Null).await;
}

/// A report that overflows an observer's queue holds the reporter's next
/// frames (protocol.md §3.4): the engine reads nothing more from it until the
/// queue is back to half its limit or `REPORT_BACKPRESSURE_WAIT` (250 ms)
/// passed. Here the target never answers, so the wait runs out.
#[tokio::test]
async fn a_report_that_overflows_a_queue_holds_the_reporters_next_frames() {
    let t = spawn_engine(ObserversConfig {
        default_max_in_flight: 1,
        max_queue_per_observer: 4,
        ..ObserversConfig::default()
    })
    .await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::slow"]).await;
    let source = json!({ "function_id": "orders::create" });
    acked_observer(
        &mut orders,
        &mut sink,
        observer("slow", source, "sink::slow"),
        "orders::create",
    )
    .await;

    // One activation runs, four queue, three overflow.
    let sent = std::time::Instant::now();
    let items = (0..8)
        .map(|_| item("orders::create", &["slow"], "success"))
        .collect();
    orders.send(report(items)).await;
    let info = get(&mut orders, "slow").await;
    assert!(
        sent.elapsed() >= std::time::Duration::from_millis(250),
        "the next frame was read after {:?}",
        sent.elapsed()
    );
    assert_eq!(t.engine.observers.report_waits(), 1);
    assert_eq!(info["fires"], 5);
    assert_eq!(info["dropped"]["OVERFLOW"], 3);
    sink.invoked("sink::slow").await;
}

/// A reporter is not held for an observer whose target it hosts itself: the
/// answers that would free the queue arrive on the connection that would
/// wait.
#[tokio::test]
async fn a_reporter_that_hosts_the_target_is_not_held() {
    let t = spawn_engine(ObserversConfig {
        default_max_in_flight: 1,
        max_queue_per_observer: 4,
        ..ObserversConfig::default()
    })
    .await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    orders.register_function("orders::audit").await;
    registered(&t.engine, "default", "orders::audit").await;
    let mut watcher = connect(&t, "watcher", true).await;
    let source = json!({ "function_id": "orders::create" });
    acked_observer(
        &mut orders,
        &mut watcher,
        observer("audit", source, "orders::audit"),
        "orders::create",
    )
    .await;

    let items = (0..8)
        .map(|_| item("orders::create", &["audit"], "success"))
        .collect();
    orders.send(report(items)).await;
    let info = get(&mut orders, "audit").await;
    assert_eq!(info["dropped"]["OVERFLOW"], 3);
    assert_eq!(t.engine.observers.report_waits(), 0);
}

/// A reporter whose reports keep overflowing is not held for each of them
/// (protocol.md §3.4): after a hold, the engine reads it for at least a
/// quarter as long before it may hold it again, and drops what overflows
/// meanwhile. What it sends behind its reports, its answer to another
/// worker's call and its own call, gets through after one hold, not one hold
/// per report.
#[tokio::test]
async fn a_reporter_whose_reports_keep_overflowing_is_held_once_not_per_report() {
    let t = spawn_engine(ObserversConfig {
        default_max_in_flight: 1,
        max_queue_per_observer: 4,
        ..ObserversConfig::default()
    })
    .await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    orders.register_function("orders::ping").await;
    registered(&t.engine, "default", "orders::ping").await;
    let mut sink = host(&t, "sink", &["sink::slow"]).await;
    let mut caller = connect(&t, "caller", true).await;
    let source = json!({ "function_id": "orders::create" });
    acked_observer(
        &mut orders,
        &mut sink,
        observer("slow", source, "sink::slow"),
        "orders::create",
    )
    .await;

    // Each report overflows the queue: one hold per report would take 10 s.
    let sent = std::time::Instant::now();
    for _ in 0..40 {
        let items = (0..8)
            .map(|_| item("orders::create", &["slow"], "success"))
            .collect();
        orders.send(report(items)).await;
    }
    let call = caller.call("orders::ping", json!({})).await;
    orders.serve("orders::ping", json!("pong")).await;
    let info = get(&mut orders, "slow").await;
    assert_eq!(caller.result(call).await["result"], "pong");
    assert!(
        sent.elapsed() < std::time::Duration::from_millis(1000),
        "answered after {:?}",
        sent.elapsed()
    );
    assert_eq!(t.engine.observers.report_waits(), 1);
    assert_eq!(info["fires"], 5);
    assert_eq!(info["dropped"]["OVERFLOW"], 40 * 8 - 5);
    sink.invoked("sink::slow").await;
}

/// Registers `http::on-request` (private, observed with args `{ path }`) and
/// `http::auto` on an `observe.v1` host that acks everything.
async fn http_owner(t: &TestEngine) -> Client {
    let mut http = connect(t, "http", true).await;
    http.register_function_with(json!({
        "type": "registerfunction",
        "id": "http::on-request",
        "args_format": {
            "type": "object",
            "required": ["path"],
            "properties": { "path": { "type": "string" } }
        },
        "private": true
    }))
    .await;
    http.register_function("http::auto").await;
    registered(&t.engine, "default", "http::on-request").await;
    registered(&t.engine, "default", "http::auto").await;
    http
}

fn route(id: &str, path: &str, target: &str) -> Value {
    observer(
        id,
        json!({ "function_id": "http::on-request", "args": { "path": path } }),
        target,
    )
}

#[tokio::test]
async fn a_call_through_an_observer_goes_to_the_stored_target_and_answers_the_host() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut http = http_owner(&t).await;
    let mut users = host(&t, "users", &["users::get"]).await;
    // The same id in another namespace: a host naming that namespace on a
    // call through an observer still reaches the observer's target (D13).
    let mut acme = Client::open(t.port, "acme-users").await;
    acme.send(json!({
        "type": "invokefunction",
        "function_id": "engine::workers::register",
        "data": {
            "runtime": "test", "version": "0.25.0", "name": "acme-users",
            "namespace": "acme", "features": ["observe.v1"]
        },
        "action": { "type": "void" },
    }))
    .await;
    acme.register_function("users::get").await;
    registered(&t.engine, "acme", "users::get").await;

    let mut frame = route("route", "/users/:id", "users::get");
    frame["metadata"] = json!({ "team": "users" });
    users.observe_active(frame).await;

    let call = http
        .call_with(
            "users::get",
            json!({ "path": "/users/7" }),
            json!({
                "namespace": "acme",
                "activation": { "observer_id": "route" },
                "caller": { "function_id": "http::on-request", "invocation_id": "inv-request" }
            }),
        )
        .await;
    let delivered = users.invoked("users::get").await;
    assert_eq!(delivered["data"]["path"], "/users/7");
    assert_eq!(
        delivered["metadata"],
        json!({ "team": "users" }),
        "the observer's sidecar"
    );
    assert_eq!(delivered["observe_depth"], 1);
    assert_eq!(delivered["activation"]["observer_id"], "route");
    assert!(delivered["activation"]["activation_id"].is_string());
    assert_eq!(delivered["caller"]["worker_name"], "http");
    assert_eq!(delivered["caller"]["worker_id"], http.worker_id.to_string());
    assert_eq!(delivered["caller"]["function_id"], "http::on-request");
    users.reply(&delivered, json!({ "user": 7 })).await;

    let answer = http.result(call).await;
    assert_eq!(answer["result"], json!({ "user": 7 }), "{answer}");
    assert_eq!(get(&mut http, "route").await["fires"], 1);
    assert!(!acme.has_seen(|f| f["type"] == "invokefunction" && f["function_id"] == "users::get"));
}

#[tokio::test]
async fn calls_through_an_observer_that_are_refused() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut http = http_owner(&t).await;
    let mut users = host(&t, "users", &["users::get"]).await;
    let mut frame = route("route", "/users/:id", "users::get");
    frame["max_in_flight"] = json!(1);
    users.observe_active(frame).await;
    let waiting = users
        .observe(route("waiting", "/later", "users::missing"))
        .await;
    assert_eq!(waiting["state"], "pending");

    let obs_call = |observer_id: &str, function_id: &str, extra: Value| {
        let mut fields = json!({ "activation": { "observer_id": observer_id } });
        for (key, value) in extra.as_object().unwrap() {
            fields[key] = value.clone();
        }
        (function_id.to_string(), fields)
    };
    let cases = [
        (
            "OBSERVER_NOT_FOUND",
            obs_call("no-such-observer", "users::get", json!({})),
        ),
        (
            "OBSERVER_NOT_ACTIVE",
            obs_call("waiting", "users::missing", json!({})),
        ),
        (
            "LOOP_GUARD",
            obs_call("route", "users::get", json!({ "observe_depth": 8 })),
        ),
    ];
    for (code, (function_id, fields)) in cases {
        let call = http.call_with(&function_id, json!({}), fields).await;
        let answer = http.result(call).await;
        assert_eq!(answer["error"]["code"], code, "{answer}");
    }
    let mut stranger = connect(&t, "stranger", true).await;
    let call = stranger
        .call_with(
            "users::get",
            json!({}),
            json!({ "activation": { "observer_id": "route" } }),
        )
        .await;
    assert_eq!(
        stranger.result(call).await["error"]["code"],
        "NOT_FUNCTION_OWNER"
    );

    // One call in flight is the limit: the host is waiting for the result,
    // so the next one fails instead of queueing.
    let (_, fields) = obs_call("route", "users::get", json!({}));
    let first = http
        .call_with("users::get", json!({ "n": 1 }), fields.clone())
        .await;
    let delivered = users.invoked("users::get").await;
    let second = http
        .call_with("users::get", json!({ "n": 2 }), fields.clone())
        .await;
    assert_eq!(http.result(second).await["error"]["code"], "OVERFLOW");
    users.reply(&delivered, json!("first")).await;
    assert_eq!(http.result(first).await["result"], "first");
    // The slot is free again.
    let third = http
        .call_with("users::get", json!({ "n": 3 }), fields)
        .await;
    let delivered = users.invoked("users::get").await;
    users.reply(&delivered, json!("third")).await;
    assert_eq!(http.result(third).await["result"], "third");

    let info = get(&mut http, "route").await;
    assert_eq!(info["dropped"]["LOOP_GUARD"], 1, "{info}");
    assert_eq!(info["dropped"]["OVERFLOW"], 1, "{info}");
    assert!(
        info["dropped"].get("NOT_FUNCTION_OWNER").is_none(),
        "the caller got the refusal: no drop: {info}"
    );
    assert_eq!(info["fires"], 2);
}

/// A fire-and-forget call through an observer that the engine refuses gets
/// no answer: it is dropped and counted under the refusal's code (decision
/// 13), on the observer when it exists.
#[tokio::test]
async fn a_refused_fire_and_forget_call_through_an_observer_is_counted() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut http = http_owner(&t).await;
    let mut users = host(&t, "users", &["users::get"]).await;
    users
        .observe_active(route("route", "/users/:id", "users::get"))
        .await;
    let waiting = users
        .observe(route("waiting", "/later", "users::missing"))
        .await;
    assert_eq!(waiting["state"], "pending");
    let void = |observer_id: &str| json!({ "activation": { "observer_id": observer_id }, "action": { "type": "void" } });

    let mut stranger = connect(&t, "stranger", true).await;
    stranger
        .call_with("users::get", json!({}), void("route"))
        .await;
    http.call_with("users::missing", json!({}), void("waiting"))
        .await;
    http.call_with("users::get", json!({}), void("no-such-observer"))
        .await;
    // No invocation id: nobody can wait for the answer either.
    http.send(json!({
        "type": "invokefunction",
        "function_id": "users::missing",
        "data": {},
        "activation": { "observer_id": "waiting" },
    }))
    .await;

    get(&mut stranger, "route").await;
    let route = get(&mut http, "route").await;
    assert_eq!(route["dropped"]["NOT_FUNCTION_OWNER"], 1, "{route}");
    assert_eq!(route["fires"], 0);
    let waiting = get(&mut http, "waiting").await;
    assert_eq!(waiting["dropped"]["OBSERVER_NOT_ACTIVE"], 2, "{waiting}");
    for client in [&mut http, &mut stranger] {
        assert!(
            !client.has_seen(|f| f["type"] == "invocationresult" && f["error"].is_object()),
            "no answer to a fire-and-forget call"
        );
    }
    assert!(!users.has_seen(|f| f["type"] == "invokefunction" && f["function_id"] == "users::get"));
}

#[tokio::test]
async fn a_call_through_an_observer_whose_target_never_answers_times_out() {
    let t = spawn_engine(ObserversConfig {
        activation_timeout_ms: 150,
        ..ObserversConfig::default()
    })
    .await;
    let mut http = http_owner(&t).await;
    let mut users = host(&t, "users", &["users::get"]).await;
    let mut frame = route("route", "/users/:id", "users::get");
    frame["max_in_flight"] = json!(1);
    users.observe_active(frame).await;

    let fields = json!({ "activation": { "observer_id": "route" } });
    let call = http
        .call_with("users::get", json!({}), fields.clone())
        .await;
    users.invoked("users::get").await; // never answered
    assert_eq!(http.result(call).await["error"]["code"], "TIMEOUT");
    let info = get(&mut http, "route").await;
    assert_eq!(info["activation_failures"]["TIMEOUT"], 1, "{info}");

    let call = http.call_with("users::get", json!({}), fields).await;
    let delivered = users.invoked("users::get").await;
    users.reply(&delivered, json!(true)).await;
    assert_eq!(
        http.result(call).await["result"],
        true,
        "the slot was freed"
    );
}

#[tokio::test]
async fn a_call_through_an_observer_releases_legacy_depth_on_timeout() {
    let t = spawn_engine(ObserversConfig {
        activation_timeout_ms: 150,
        ..ObserversConfig::default()
    })
    .await;
    let mut http = http_owner(&t).await;
    let mut users = host_with(&t, "users", &[], &["users::get"]).await;
    users
        .observe_active(route("route", "/users/:id", "users::get"))
        .await;
    let target = t
        .engine
        .worker_registry
        .get_worker(&users.worker_id)
        .unwrap();

    http.send(json!({
        "type": "invokefunction",
        "function_id": "users::get",
        "data": {},
        "activation": { "observer_id": "route" },
    }))
    .await;
    users.invoked("users::get").await; // never answered
    assert!(
        eventually(|| {
            t.engine
                .observers
                .get_info(&t.engine, None, "route")
                .is_ok_and(|info| info.activation_failures.get("TIMEOUT") == Some(&1))
        })
        .await
    );
    assert_eq!(target.inflight_depth(), None);

    // An ID that the caller chose gives the depth back too, and stays
    // reserved until the late reply, which answers no other call.
    let id = uuid::Uuid::new_v4();
    let call = json!({
        "type": "invokefunction",
        "invocation_id": id,
        "function_id": "users::get",
        "data": {},
        "activation": { "observer_id": "route" },
    });
    http.send(call.clone()).await;
    let delivery = users.invoked("users::get").await;
    assert_eq!(http.result(id).await["error"]["code"], "TIMEOUT");
    assert_eq!(target.inflight_depth(), None);

    http.send(call.clone()).await;
    let refused = http.result(id).await;
    assert_eq!(
        refused["error"]["code"], "invocation_id_in_use",
        "{refused}"
    );
    users.reply(&delivery, json!("late")).await;
    get(&mut users, "route").await; // the engine has read the reply
    http.send(call).await;
    let again = users.invoked("users::get").await;
    users.reply(&again, json!("in time")).await;
    assert_eq!(http.result(id).await["result"], "in time");
}

#[tokio::test]
async fn local_dispatch_is_off_under_rbac_middleware() {
    let t = spawn(Setup {
        middleware_function_id: Some("test::middleware".to_string()),
        ..Setup::default()
    })
    .await;
    in_process(&t.engine, "test::middleware", |_| Value::Null);
    let (_owner, announced) = owner(&t, "orders", &["orders::create"]).await;
    assert_eq!(
        announced[0]["local_dispatch"], false,
        "a local call would skip the middleware"
    );
}

/// Under RBAC middleware, a host's call of its own private function skips
/// the middleware (v2 §6): the middleware's forward would come from another
/// connection, which a private function refuses. So the host may run it
/// in-process, and a call it sends reaches it and its observers. Its calls
/// of every other function still go through the middleware.
#[tokio::test]
async fn a_hosts_call_of_its_private_function_skips_the_middleware() {
    let t = spawn(Setup {
        middleware_function_id: Some("test::middleware".to_string()),
        ..Setup::default()
    })
    .await;
    let intercepted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let intercepted = intercepted.clone();
        in_process(&t.engine, "test::middleware", move |input| {
            intercepted
                .lock()
                .unwrap()
                .push(input["function_id"].clone());
            json!("from the middleware")
        });
    }
    let mut cron = connect(&t, "cron", true).await;
    cron.register_function_with(json!({
        "type": "registerfunction",
        "id": "cron::on-tick",
        "private": true,
    }))
    .await;
    let private = function_registered(&mut cron, "cron::on-tick").await;
    assert_eq!(
        private["local_dispatch"], true,
        "its host's calls skip the middleware: {private}"
    );
    cron.register_function("cron::status").await;
    let public = function_registered(&mut cron, "cron::status").await;
    assert_eq!(public["local_dispatch"], false, "{public}");

    let mut sink = host(&t, "sink", &["sink::ticks"]).await;
    sink.observe_active(observer(
        "obs-ticks",
        json!({ "function_id": "cron::on-tick", "capture": ["input"] }),
        "sink::ticks",
    ))
    .await;

    let tick = json!({ "expression": "0 * * * * * *", "scheduled_time": "t0" });
    let call = cron.call("cron::on-tick", tick.clone()).await;
    let invoke = cron.invoked("cron::on-tick").await;
    cron.reply(&invoke, tick.clone()).await;
    let answer = cron.result(call).await;
    assert_eq!(answer["result"], tick, "{answer}");
    let delivered = sink.invoked("sink::ticks").await;
    assert_eq!(delivered["data"]["input"], tick);
    sink.reply(&delivered, Value::Null).await;

    let call = cron.call("cron::status", json!({})).await;
    assert_eq!(cron.result(call).await["result"], "from the middleware");
    assert_eq!(*intercepted.lock().unwrap(), vec![json!("cron::status")]);
}

/// A call for one observer (decision 52) under RBAC middleware. The host's
/// call of its own private function skips the middleware and reaches the
/// function with its metadata, where the match hook reads `for_observer`. A
/// call of a function it does not host privately reaches the middleware,
/// whose own invocation carries that metadata: the function sees
/// `for_observer` only when the middleware forwards it.
#[tokio::test]
async fn under_middleware_a_call_for_one_observer_keeps_its_metadata_on_a_private_function() {
    let t = spawn(Setup {
        middleware_function_id: Some("test::middleware".to_string()),
        ..Setup::default()
    })
    .await;
    let mut middleware = host(&t, "middleware", &["test::middleware"]).await;
    let mut tmux = connect(&t, "tmux", true).await;
    tmux.register_function_with(json!({
        "type": "registerfunction",
        "id": "tmux::on-changed",
        "private": true,
    }))
    .await;
    function_registered(&mut tmux, "tmux::on-changed").await;
    tmux.register_function("tmux::status").await;
    function_registered(&mut tmux, "tmux::status").await;

    let for_a = json!({ "for_observer": "obs-a" });
    let change = json!({ "session": "s1", "n": 0 });
    let call = tmux
        .call_with(
            "tmux::on-changed",
            change.clone(),
            json!({ "metadata": for_a }),
        )
        .await;
    let invoke = tmux.invoked("tmux::on-changed").await;
    assert_eq!(invoke["metadata"], for_a, "{invoke}");
    tmux.reply(&invoke, change.clone()).await;
    assert_eq!(tmux.result(call).await["result"], change);

    let call = tmux
        .call_with(
            "tmux::status",
            json!({ "session": "s1" }),
            json!({ "metadata": for_a }),
        )
        .await;
    let intercepted = middleware.invoked("test::middleware").await;
    assert_eq!(intercepted["data"]["function_id"], "tmux::status");
    assert_eq!(intercepted["data"]["payload"], json!({ "session": "s1" }));
    assert_eq!(
        intercepted["metadata"], for_a,
        "the middleware's own metadata: {intercepted}"
    );
    middleware
        .reply(&intercepted, json!("from the middleware"))
        .await;
    assert_eq!(tmux.result(call).await["result"], "from the middleware");
    assert!(
        !tmux.has_seen(|f| f["type"] == "invokefunction" && f["function_id"] == "tmux::status"),
        "the middleware did not forward the call"
    );
}

#[tokio::test]
async fn local_dispatch_needs_the_connection_to_be_allowed_to_call_the_function() {
    let rbac = json!({ "expose_functions": ["match(\"api::*\")"] });
    let t = spawn_engine_with(ObserversConfig::default(), Some(rbac)).await;
    let (_owner, announced) = owner(&t, "jobs", &["api::job", "internal::job"]).await;
    assert_eq!(announced[0]["local_dispatch"], true);
    assert_eq!(announced[1]["local_dispatch"], false);

    let t = spawn_engine(ObserversConfig {
        local_dispatch: false,
        ..ObserversConfig::default()
    })
    .await;
    let (_owner, announced) = owner(&t, "jobs", &["api::job"]).await;
    assert_eq!(
        announced[0]["local_dispatch"], false,
        "observers.local_dispatch: false"
    );
}

#[tokio::test]
async fn a_legacy_owner_needs_no_acks() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut legacy = connect(&t, "legacy", false).await;
    legacy.register_function("legacy::fn").await;
    registered(&t.engine, "default", "legacy::fn").await;
    let _sink = host(&t, "sink", &["sink::legacy"]).await;
    let mut watcher = connect(&t, "watcher", true).await;
    watcher
        .observe_active(observer(
            "obs-legacy",
            json!({ "function_id": "legacy::fn" }),
            "sink::legacy",
        ))
        .await;

    get(&mut legacy, "obs-legacy").await;
    assert!(
        !legacy.has_seen(|f| { f["type"] == "functionregistered" || f["type"] == "observeradded" })
    );
}

/// A worker whose registrations landed before it declared its features (the
/// namespace grace fixed its namespace first) gets `functionregistered` when
/// it declares `observe.v1`, and from then on acks its observers.
#[tokio::test]
async fn features_declared_after_the_registrations_still_start_owner_sync() {
    let t = spawn(Setup {
        namespace_grace_ms: Some(50),
        ..Setup::default()
    })
    .await;
    let mut late = Client::open(t.port, "late").await;
    late.manual_acks();
    late.register_function("late::fn").await;
    registered(&t.engine, "default", "late::fn").await;
    let mut sink = host(&t, "sink", &["sink::late"]).await;
    // Nothing declared yet: an owner without observe, no ack needed.
    sink.observe_active(observer(
        "obs-early",
        json!({ "function_id": "late::fn" }),
        "sink::late",
    ))
    .await;

    late.announce(true).await;
    let set = function_registered(&mut late, "late::fn").await;
    assert_eq!(set["observers"][0]["id"], "obs-early", "{set}");
    sink.state_becomes("obs-early", "pending").await;
    ack(&mut late, "late::fn", "obs-early", &set["revision"]).await;
    sink.state_becomes("obs-early", "active").await;
}

#[tokio::test]
async fn local_invocation_stats_count_the_owners_functions_only() {
    use iii::workers::observability::metrics::get_metrics_accumulator;

    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut owner, _) = owner(&t, "stats", &["stats-owner::fn"]).await;
    let stats = json!({
        "type": "localinvocationstats",
        "window_ms": 10_000,
        "functions": [
            { "function_id": "stats-owner::fn", "count": 5, "errors": 1, "duration_ms_sum": 2.5 },
            { "function_id": "stats-owner::not-mine", "count": 7 }
        ],
        "dropped_reports": [{ "function_id": "stats-owner::fn", "reason": "BUFFER_FULL", "count": 2 }]
    });
    owner.send(stats.clone()).await;
    get(&mut owner, "barrier").await;
    let acc = get_metrics_accumulator();
    assert_eq!(acc.get_function_count("stats-owner::fn"), Some(5));
    assert_eq!(acc.get_function_count("stats-owner::not-mine"), None);

    let mut other = connect(&t, "other", true).await;
    other.send(stats).await;
    get(&mut other, "barrier").await;
    assert_eq!(
        acc.get_function_count("stats-owner::fn"),
        Some(5),
        "only the owner reports a function's local invocations"
    );
}

#[tokio::test]
async fn a_disposed_observer_frees_its_owner_slot() {
    // At max_per_function, disposing one observer lets the next one in, and
    // the owner hears both.
    let t = spawn_engine(ObserversConfig {
        max_per_function: 1,
        ..ObserversConfig::default()
    })
    .await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    let source = json!({ "function_id": "orders::create" });
    acked_observer(
        &mut orders,
        &mut sink,
        observer("first", source.clone(), "sink::orders"),
        "orders::create",
    )
    .await;
    let over = sink
        .observe(observer("second", source.clone(), "sink::orders"))
        .await;
    assert_eq!(over["error"]["code"], "LIMIT_EXCEEDED");

    sink.send(json!({ "type": "unobserve", "id": "first" }))
        .await;
    removed(&mut orders, "first").await;
    assert!(eventually(|| t.engine.observers.get("first").is_none()).await);
    acked_observer(
        &mut orders,
        &mut sink,
        observer("second", source, "sink::orders"),
        "orders::create",
    )
    .await;
}

/// The next owner-sync frame, in arrival order.
async fn next_sync(client: &mut Client) -> Value {
    client
        .expect("owner-sync frame", |f| {
            matches!(
                f["type"].as_str(),
                Some("functionregistered" | "observeradded" | "observerremoved")
            )
        })
        .await
}

/// The sequence protocol.md §2.3 fixes: the registration ack, then one
/// message per add and remove, each one revision up, and nothing else.
#[tokio::test]
async fn owner_sync_frames_arrive_in_protocol_order() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut orders = connect(&t, "orders", true).await;
    orders.manual_acks();
    orders.register_function("orders::create").await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    let source = json!({ "function_id": "orders::create" });

    let first = next_sync(&mut orders).await;
    assert_eq!(
        (first["type"].as_str(), first["revision"].as_u64()),
        (Some("functionregistered"), Some(1))
    );
    sink.observe(observer("a", source.clone(), "sink::orders"))
        .await;
    sink.observe(observer("b", source.clone(), "sink::orders"))
        .await;
    sink.send(json!({ "type": "unobserve", "id": "a" })).await;
    let mut seen = Vec::new();
    for _ in 0..3 {
        let frame = next_sync(&mut orders).await;
        let id = frame["observer"]["id"]
            .as_str()
            .or(frame["id"].as_str())
            .map(str::to_string);
        seen.push((
            frame["type"].as_str().unwrap().to_string(),
            id.unwrap(),
            frame["revision"].as_u64().unwrap(),
        ));
    }
    assert_eq!(
        seen,
        vec![
            ("observeradded".to_string(), "a".to_string(), 2),
            ("observeradded".to_string(), "b".to_string(), 3),
            ("observerremoved".to_string(), "a".to_string(), 4),
        ]
    );
    get(&mut orders, "b").await;
    assert!(!orders.has_seen(|f| matches!(
        f["type"].as_str(),
        Some("functionregistered" | "observeradded" | "observerremoved")
    )));
}

#[tokio::test]
async fn acks_that_answer_no_announcement_are_ignored() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    sink.observe(observer(
        "obs",
        json!({ "function_id": "orders::create" }),
        "sink::orders",
    ))
    .await;
    let added_frame = added(&mut orders, "obs").await;

    // From a connection that does not own the function.
    let mut intruder = connect(&t, "intruder", true).await;
    ack(
        &mut intruder,
        "orders::create",
        "obs",
        &added_frame["revision"],
    )
    .await;
    assert_eq!(get(&mut intruder, "obs").await["state"], "pending");

    // The owner's, twice: the second changes nothing.
    ack(
        &mut orders,
        "orders::create",
        "obs",
        &added_frame["revision"],
    )
    .await;
    ack(
        &mut orders,
        "orders::create",
        "obs",
        &added_frame["revision"],
    )
    .await;
    sink.state_becomes("obs", "active").await;
    assert_eq!(get(&mut orders, "obs").await["state"], "active");
    assert!(!sink.has_seen(|f| f["type"] == "observerstatechanged" && f["id"] == "obs"));

    // For an observer that is gone.
    sink.send(json!({ "type": "unobserve", "id": "obs" })).await;
    removed(&mut orders, "obs").await;
    ack(&mut orders, "orders::create", "obs", &json!(99)).await;
    reject(&mut orders, "orders::create", "obs", &json!(99), "NOPE").await;
    let gone = orders
        .call("engine::observers::get", json!({ "id": "obs" }))
        .await;
    assert_eq!(
        orders.result(gone).await["error"]["code"],
        "OBSERVER_NOT_FOUND"
    );
}

#[tokio::test]
async fn a_conflicting_registration_gets_no_functionregistered() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (_orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut rival = connect(&t, "rival", true).await;
    rival.register_function("orders::create").await;
    let rejected = rival
        .expect("registrationrejected", |f| {
            f["type"] == "registrationrejected"
        })
        .await;
    assert_eq!(rejected["code"], "FUNCTION_NAMESPACE_CONFLICT");
    get(&mut rival, "barrier").await;
    assert!(!rival.has_seen(|f| f["type"] == "functionregistered"));
}

/// The owner lets an observer go as soon as its observing worker leaves
/// (the observer is suspended and cannot become active), and hears nothing
/// more when the grace period then ends.
#[tokio::test]
async fn the_owner_hears_observerremoved_when_the_observing_worker_leaves() {
    let t = spawn_engine(ObserversConfig {
        observer_grace_ms: 300,
        ..ObserversConfig::default()
    })
    .await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let _sink = host(&t, "sink", &["sink::orders"]).await;
    let mut watcher = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut watcher,
        observer(
            "obs-graced",
            json!({ "function_id": "orders::create" }),
            "sink::orders",
        ),
        "orders::create",
    )
    .await;
    watcher.disconnect().await;
    let removal = removed(&mut orders, "obs-graced").await;
    assert_eq!(removal["revision"], 3);
    assert_eq!(
        state(&t, "obs-graced"),
        Some(ObserverState::Suspended),
        "removed from its owner while its grace period runs"
    );

    assert!(
        eventually(|| state(&t, "obs-graced").is_none()).await,
        "disposed when the grace period ends"
    );
    get(&mut orders, "barrier").await;
    assert!(
        !orders.has_seen(|f| is_removal(f) && f["id"] == "obs-graced"),
        "one observerremoved per observer the owner held"
    );
}

/// A host that registers the function while an observer's observing worker
/// is away is not told about that observer: its `accepted()` would resolve
/// for an observer that cannot be called through (`OBSERVER_NOT_ACTIVE`).
/// When the worker reattaches, the host gets `observeradded` and the
/// observer goes active on its ack.
#[tokio::test]
async fn an_observer_whose_worker_is_away_is_announced_when_it_reattaches() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    let mut watcher = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut watcher,
        observer(
            "obs-away",
            json!({ "function_id": "orders::create" }),
            "sink::orders",
        ),
        "orders::create",
    )
    .await;
    let (previous, token) = (watcher.worker_id, watcher.reattach_token.clone());
    watcher.disconnect().await;
    removed(&mut orders, "obs-away").await;

    // The host restarts within the grace period.
    orders.disconnect().await;
    assert!(
        eventually(|| t
            .engine
            .functions
            .get("default", "orders::create")
            .is_none())
        .await
    );
    let (mut orders, announced) = owner(&t, "orders-2", &["orders::create"]).await;
    assert_eq!(announced[0]["observers"], json!([]), "{}", announced[0]);
    assert_eq!(state(&t, "obs-away"), Some(ObserverState::Suspended));

    let mut watcher = Client::connect_with(t.port, "watcher", true, Some((previous, token))).await;
    let added = added(&mut orders, "obs-away").await;
    assert_eq!(get(&mut orders, "obs-away").await["state"], "pending");
    ack(
        &mut orders,
        "orders::create",
        "obs-away",
        &added["revision"],
    )
    .await;
    watcher.state_becomes("obs-away", "active").await;

    // A call through it, made after the ack, reaches its target.
    let call = orders
        .call_with(
            "sink::orders",
            json!({ "initial": true }),
            json!({ "activation": { "observer_id": "obs-away" } }),
        )
        .await;
    let invoked = sink.invoked("sink::orders").await;
    assert_eq!(invoked["data"]["initial"], true);
    sink.reply(&invoked, json!({ "ok": true })).await;
    assert_eq!(orders.result(call).await["result"], json!({ "ok": true }));
}

/// A returning observer is not announced until the target its worker is
/// replaying exists again. Observers of one function keep their creation
/// order even when a later target returns first.
#[tokio::test]
async fn returning_observers_wait_for_their_targets_before_owner_hooks_run() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut watcher = host(&t, "watcher", &["sink::first", "sink::second"]).await;
    for (id, target) in [("obs-first", "sink::first"), ("obs-second", "sink::second")] {
        acked_observer(
            &mut orders,
            &mut watcher,
            observer(id, json!({ "function_id": "orders::create" }), target),
            "orders::create",
        )
        .await;
    }
    let (previous, token) = (watcher.worker_id, watcher.reattach_token.clone());
    watcher.disconnect().await;
    removed(&mut orders, "obs-first").await;
    removed(&mut orders, "obs-second").await;
    orders.disconnect().await;
    assert!(
        eventually(|| {
            t.engine
                .functions
                .get("default", "orders::create")
                .is_none()
                && t.engine.functions.get("default", "sink::first").is_none()
                && t.engine.functions.get("default", "sink::second").is_none()
        })
        .await
    );

    let mut watcher = Client::connect_with(t.port, "watcher", true, Some((previous, token))).await;
    watcher.register_function("sink::second").await;
    registered(&t.engine, "default", "sink::second").await;

    let (mut orders, registrations) = owner(&t, "orders-2", &["orders::create"]).await;
    assert_eq!(
        registrations[0]["observers"],
        json!([]),
        "the later returning observer waits behind the first target"
    );
    get(&mut orders, "obs-first").await;
    assert!(
        !orders.has_seen(|frame| frame["type"] == "observeradded"),
        "owner hooks must not run before the first target is replayed"
    );

    watcher.register_function("sink::first").await;
    let first = added(&mut orders, "obs-first").await;
    let call = orders.call("sink::first", json!({ "ready": true })).await;
    let invoked = watcher.invoked("sink::first").await;
    watcher.reply(&invoked, json!({ "accepted": true })).await;
    assert_eq!(
        orders.result(call).await["result"],
        json!({ "accepted": true }),
        "the target exists before its owner's callback can call it"
    );
    let second = added(&mut orders, "obs-second").await;
    ack(
        &mut orders,
        "orders::create",
        "obs-first",
        &first["revision"],
    )
    .await;
    ack(
        &mut orders,
        "orders::create",
        "obs-second",
        &second["revision"],
    )
    .await;
    watcher.state_becomes("obs-first", "active").await;
    watcher.state_becomes("obs-second", "active").await;
}

/// A returning observer whose target is absent holds later announcements in
/// creation order. Disposing it releases the ready observer behind it.
#[tokio::test]
async fn disposing_a_blocked_returning_observer_releases_the_next_one() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut watcher = host(&t, "watcher", &["sink::first", "sink::second"]).await;
    for (id, target) in [
        ("obs-blocking", "sink::first"),
        ("obs-ready", "sink::second"),
    ] {
        acked_observer(
            &mut orders,
            &mut watcher,
            observer(id, json!({ "function_id": "orders::create" }), target),
            "orders::create",
        )
        .await;
    }
    let (previous, token) = (watcher.worker_id, watcher.reattach_token.clone());
    watcher.disconnect().await;
    removed(&mut orders, "obs-blocking").await;
    removed(&mut orders, "obs-ready").await;
    assert!(
        eventually(|| {
            t.engine.functions.get("default", "sink::first").is_none()
                && t.engine.functions.get("default", "sink::second").is_none()
        })
        .await
    );

    let mut watcher = Client::connect_with(t.port, "watcher", true, Some((previous, token))).await;
    watcher.register_function("sink::second").await;
    registered(&t.engine, "default", "sink::second").await;
    get(&mut orders, "obs-blocking").await;
    assert!(
        !orders.has_seen(|frame| frame["type"] == "observeradded"),
        "the ready observer stays behind its earlier blocked peer"
    );

    watcher
        .send(json!({ "type": "unobserve", "id": "obs-blocking" }))
        .await;
    let ready = added(&mut orders, "obs-ready").await;
    ack(
        &mut orders,
        "orders::create",
        "obs-ready",
        &ready["revision"],
    )
    .await;
    watcher.state_becomes("obs-ready", "active").await;
}

/// A returning observer from another worker also stops blocking later
/// announcements when that worker disconnects again.
#[tokio::test]
async fn disconnecting_a_blocked_returning_worker_releases_the_next_one() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut first = host(&t, "first", &["sink::first"]).await;
    let mut second = host(&t, "second", &["sink::second"]).await;
    acked_observer(
        &mut orders,
        &mut first,
        observer(
            "obs-blocking-worker",
            json!({ "function_id": "orders::create" }),
            "sink::first",
        ),
        "orders::create",
    )
    .await;
    acked_observer(
        &mut orders,
        &mut second,
        observer(
            "obs-ready-worker",
            json!({ "function_id": "orders::create" }),
            "sink::second",
        ),
        "orders::create",
    )
    .await;
    let first_identity = (first.worker_id, first.reattach_token.clone());
    let second_identity = (second.worker_id, second.reattach_token.clone());
    first.disconnect().await;
    second.disconnect().await;
    removed(&mut orders, "obs-blocking-worker").await;
    removed(&mut orders, "obs-ready-worker").await;
    assert!(
        eventually(|| {
            t.engine.functions.get("default", "sink::first").is_none()
                && t.engine.functions.get("default", "sink::second").is_none()
        })
        .await
    );

    let first = Client::connect_with(t.port, "first", true, Some(first_identity)).await;
    // A `Reattach` moves the observers once the worker holds its name, after
    // its register: wait for it, so the second worker returns behind it.
    assert!(
        eventually(|| {
            t.engine
                .observers
                .get_info(&t.engine, None, "obs-blocking-worker")
                .is_ok_and(|info| info.worker.worker_id == first.worker_id.to_string())
        })
        .await,
        "the first worker takes its observer back"
    );
    let mut second = Client::connect_with(t.port, "second", true, Some(second_identity)).await;
    second.register_function("sink::second").await;
    registered(&t.engine, "default", "sink::second").await;
    get(&mut orders, "obs-blocking-worker").await;
    assert!(
        !orders.has_seen(|frame| frame["type"] == "observeradded"),
        "the later worker waits behind the earlier returning observer"
    );

    first.disconnect().await;
    let ready = added(&mut orders, "obs-ready-worker").await;
    ack(
        &mut orders,
        "orders::create",
        "obs-ready-worker",
        &ready["revision"],
    )
    .await;
    second.state_becomes("obs-ready-worker", "active").await;
}

/// A reattaching worker's observers reach each function's owner in the
/// order they were created, as `functionregistered` lists them, so the
/// owner's hooks run in that order.
#[tokio::test]
async fn returning_observers_are_announced_in_creation_order() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let _sink = host(&t, "sink", &["sink::orders"]).await;
    let mut watcher = connect(&t, "watcher", true).await;
    let ids: Vec<String> = (0..12).map(|n| format!("obs-{n:02}")).collect();
    for id in &ids {
        acked_observer(
            &mut orders,
            &mut watcher,
            observer(
                id,
                json!({ "function_id": "orders::create" }),
                "sink::orders",
            ),
            "orders::create",
        )
        .await;
    }
    let (previous, token) = (watcher.worker_id, watcher.reattach_token.clone());
    watcher.disconnect().await;
    for id in &ids {
        removed(&mut orders, id).await;
    }

    let _watcher = Client::connect_with(t.port, "watcher", true, Some((previous, token))).await;
    let mut order = Vec::new();
    let mut revisions = Vec::new();
    for _ in &ids {
        let frame = orders
            .expect("observeradded", |f| f["type"] == "observeradded")
            .await;
        order.push(frame["observer"]["id"].as_str().unwrap().to_string());
        revisions.push(frame["revision"].as_u64().unwrap());
    }
    assert_eq!(order, ids);
    assert!(revisions.windows(2).all(|w| w[0] < w[1]), "{revisions:?}");
}

/// The observer a worker keeps under a stable id (a queue consumer's), with
/// `generation` in its metadata sidecar so a delivery names the observer
/// that made it.
fn stable(generation: u64, target: &str) -> Value {
    let mut frame = observer(
        "obs-stable",
        json!({ "function_id": "orders::create" }),
        target,
    );
    frame["metadata"] = json!({ "generation": generation });
    frame
}

/// Connects `name` in `namespace`, declaring `observe.v1`, and waits until
/// the engine knows it by name.
async fn connect_in(t: &TestEngine, name: &str, namespace: &str) -> Client {
    let mut client = Client::open(t.port, name).await;
    client
        .send(json!({
            "type": "invokefunction",
            "function_id": "engine::workers::register",
            "data": {
                "runtime": "test", "version": "0.25.0", "name": name,
                "namespace": namespace, "features": ["observe.v1"]
            },
            "action": { "type": "void" },
        }))
        .await;
    let id = client.worker_id;
    assert!(
        eventually(|| t.engine.worker_registry.get_worker_name(&id).as_deref() == Some(name)).await,
        "`{name}` never finished engine::workers::register"
    );
    client
}

/// Closes `client` and waits until the engine has torn its connection down,
/// so its worker name is free again.
async fn leave(t: &TestEngine, client: Client) {
    let id = client.worker_id;
    client.disconnect().await;
    assert!(
        eventually(|| t.engine.worker_registry.get_worker(&id).is_none()).await,
        "the engine still holds connection {id}"
    );
}

/// A worker back on a new connection (a restarted process, which has no
/// reattach token) observes under the ids it used before (decision 51). Its
/// `observe` replaces the suspended observer its earlier connection left:
/// the host let that one go when the worker left and hears nothing more
/// about it, the new one is announced like any new observer, and a call
/// reaches the new target once. The end of the earlier connection's grace
/// period leaves the new observer alone.
#[tokio::test]
async fn a_worker_back_on_a_new_connection_replaces_its_suspended_observer() {
    let grace = std::time::Duration::from_millis(1_500);
    let t = spawn_engine(ObserversConfig {
        observer_grace_ms: grace.as_millis() as u64,
        ..ObserversConfig::default()
    })
    .await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    let mut checkout = connect(&t, "checkout", true).await;
    let mut watcher = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut watcher,
        stable(1, "sink::orders"),
        "orders::create",
    )
    .await;
    watcher.disconnect().await;
    let left = std::time::Instant::now();
    removed(&mut orders, "obs-stable").await;
    assert_eq!(state(&t, "obs-stable"), Some(ObserverState::Suspended));

    let mut restarted = connect(&t, "watcher", true).await;
    let announced = acked_observer(
        &mut orders,
        &mut restarted,
        stable(2, "sink::orders"),
        "orders::create",
    )
    .await;
    assert_eq!(announced["observer"]["id"], "obs-stable");
    let info = get(&mut orders, "obs-stable").await;
    assert_eq!(info["worker"]["worker_id"], restarted.worker_id.to_string());
    assert_eq!(info["fires"], 0, "a new observer: {info}");

    let call = checkout.call("orders::create", json!({ "n": 1 })).await;
    let invoke = orders.invoked("orders::create").await;
    orders.reply(&invoke, json!({ "id": 1 })).await;
    checkout.result(call).await;
    let delivered = sink.invoked("sink::orders").await;
    assert_eq!(delivered["metadata"], json!({ "generation": 2 }));
    sink.reply(&delivered, Value::Null).await;
    assert!(eventually(|| t.engine.observers.fires("obs-stable") == Some(1)).await);

    // Past the earlier connection's grace period.
    tokio::time::sleep(
        grace.saturating_sub(left.elapsed()) + std::time::Duration::from_millis(300),
    )
    .await;
    assert_eq!(state(&t, "obs-stable"), Some(ObserverState::Active));
    get(&mut orders, "barrier").await;
    get(&mut sink, "barrier").await;
    assert!(
        !orders.has_seen(|f| (is_removal(f) && f["id"] == "obs-stable")
            || (f["type"] == "observeradded" && f["observer"]["id"] == "obs-stable")),
        "one observerremoved at the close, one observeradded for the new observer"
    );
    assert!(
        !sink.has_seen(|f| f["type"] == "invokefunction" && f["function_id"] == "sink::orders"),
        "one delivery"
    );
    assert!(!restarted.has_seen(|f| f["type"] == "observerstatechanged"
        && f["id"] == "obs-stable"
        && f["state"] != "active"));
}

/// A new owner's `functionregistered` lists the function's observers in
/// the order they were created: an observer that replaced a suspended one
/// (decision 51) comes after the ones created before it, and an observer
/// whose worker is away is not listed (decision 47).
#[tokio::test]
async fn a_replacing_observer_is_listed_in_its_creation_order() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let _sink = host(&t, "sink", &["sink::orders"]).await;
    let mut watcher = connect(&t, "watcher", true).await;
    let mut other = connect(&t, "other", true).await;
    let frame = |id: &str| {
        observer(
            id,
            json!({ "function_id": "orders::create" }),
            "sink::orders",
        )
    };
    for id in ["obs-1", "obs-2"] {
        acked_observer(&mut orders, &mut watcher, frame(id), "orders::create").await;
    }
    acked_observer(&mut orders, &mut other, frame("obs-3"), "orders::create").await;
    watcher.disconnect().await;
    removed(&mut orders, "obs-1").await;
    removed(&mut orders, "obs-2").await;

    // The worker, back on a new connection, observes `obs-1` again only.
    let mut restarted = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut restarted,
        frame("obs-1"),
        "orders::create",
    )
    .await;

    orders.disconnect().await;
    assert!(
        eventually(|| t
            .engine
            .functions
            .get("default", "orders::create")
            .is_none())
        .await
    );
    let (_orders, announced) = owner(&t, "orders-2", &["orders::create"]).await;
    let listed: Vec<&str> = announced[0]["observers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|observer| observer["id"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["obs-3", "obs-1"], "{}", announced[0]);
}

/// Only the worker that left takes its suspended observer's id (decision
/// 51). A connection under another worker name, or under the same name in
/// another namespace, gets `OBSERVER_ID_CONFLICT` while the grace period
/// runs; the observer stays suspended, and its host hears nothing. The
/// worker itself, back under its name, then takes the id.
#[tokio::test]
async fn only_the_same_worker_takes_over_a_suspended_observers_id() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let _sink = host(&t, "sink", &["sink::orders"]).await;
    let mut watcher = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut watcher,
        stable(1, "sink::orders"),
        "orders::create",
    )
    .await;
    watcher.disconnect().await;
    removed(&mut orders, "obs-stable").await;

    let mut other = connect(&t, "other", true).await;
    let mut elsewhere = connect_in(&t, "watcher", "acme").await;
    for client in [&mut other, &mut elsewhere] {
        let refused = client.observe(stable(2, "sink::orders")).await;
        assert_eq!(refused["state"], "error", "{}: {refused}", client.name);
        assert_eq!(refused["error"]["code"], "OBSERVER_ID_CONFLICT");
    }
    assert_eq!(state(&t, "obs-stable"), Some(ObserverState::Suspended));
    get(&mut orders, "barrier").await;
    assert!(!orders.has_seen(|f| f["type"] == "observeradded"));

    let mut restarted = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut restarted,
        stable(3, "sink::orders"),
        "orders::create",
    )
    .await;
}

/// The observer a worker's new connection replaced stays disposed (decision
/// 51). Its earlier connection, reattaching later with its token, has the
/// replayed `observe` answered `disposed`, as for any observer disposed
/// while its worker was away; the host hears nothing about it, and its
/// target receives nothing. The replacement keeps working.
#[tokio::test]
async fn the_earlier_connection_finds_its_replaced_observer_disposed() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::old", "sink::new"]).await;
    let mut checkout = connect(&t, "checkout", true).await;
    let mut watcher = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut watcher,
        stable(1, "sink::old"),
        "orders::create",
    )
    .await;
    let earlier = (watcher.worker_id, watcher.reattach_token.clone());
    watcher.disconnect().await;
    removed(&mut orders, "obs-stable").await;

    let mut restarted = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut restarted,
        stable(2, "sink::new"),
        "orders::create",
    )
    .await;
    // The new connection leaves too, which frees the worker name for the
    // earlier connection's return.
    let replacing = (restarted.worker_id, restarted.reattach_token.clone());
    leave(&t, restarted).await;
    removed(&mut orders, "obs-stable").await;

    let mut back = Client::connect_with(t.port, "watcher", true, Some(earlier)).await;
    let replay = back.observe(stable(1, "sink::old")).await;
    assert_eq!(replay["state"], "disposed", "{replay}");
    assert_eq!(replay["error"]["code"], "OBSERVER_DISCONNECTED");
    get(&mut orders, "barrier").await;
    assert!(
        !orders.has_seen(|f| f["type"] == "observeradded"),
        "the host is told nothing about the replaced observer"
    );
    leave(&t, back).await;

    // The replacement's worker reattaches: its observer comes back, and a
    // call reaches its target only.
    let mut again = Client::connect_with(t.port, "watcher", true, Some(replacing)).await;
    let announced = added(&mut orders, "obs-stable").await;
    ack(
        &mut orders,
        "orders::create",
        "obs-stable",
        &announced["revision"],
    )
    .await;
    again.state_becomes("obs-stable", "active").await;
    let call = checkout.call("orders::create", json!({ "n": 1 })).await;
    let invoke = orders.invoked("orders::create").await;
    orders.reply(&invoke, json!({ "id": 1 })).await;
    checkout.result(call).await;
    let delivered = sink.invoked("sink::new").await;
    assert_eq!(delivered["metadata"], json!({ "generation": 2 }));
    sink.reply(&delivered, Value::Null).await;
    assert!(eventually(|| t.engine.observers.fires("obs-stable") == Some(1)).await);
    get(&mut sink, "barrier").await;
    assert!(!sink.has_seen(|f| f["type"] == "invokefunction" && f["function_id"] == "sink::old"));
}

/// A restarted worker's `observe` that the engine refuses replaces nothing
/// (decision 51): the suspended observer keeps its id, so another worker
/// still gets `OBSERVER_ID_CONFLICT`, and the host hears nothing. The
/// worker's next valid `observe` replaces it.
#[tokio::test]
async fn a_refused_observe_leaves_the_suspended_observer_its_id() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let _sink = host(&t, "sink", &["sink::orders"]).await;
    let mut watcher = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut watcher,
        stable(1, "sink::orders"),
        "orders::create",
    )
    .await;
    watcher.disconnect().await;
    removed(&mut orders, "obs-stable").await;

    let mut restarted = connect(&t, "watcher", true).await;
    let mut no_fires = stable(2, "sink::orders");
    no_fires["max_fires"] = json!(0);
    for (frame, code) in [
        (no_fires, "INVALID_ARGS"),
        (stable(2, "orders::create"), "SELF_TARGET"),
    ] {
        let refused = restarted.observe(frame).await;
        assert_eq!(refused["state"], "error", "{refused}");
        assert_eq!(refused["error"]["code"], code, "{refused}");
        assert_eq!(state(&t, "obs-stable"), Some(ObserverState::Suspended));
    }
    let mut other = connect(&t, "other", true).await;
    let taken = other.observe(stable(3, "sink::orders")).await;
    assert_eq!(taken["error"]["code"], "OBSERVER_ID_CONFLICT", "{taken}");
    get(&mut orders, "barrier").await;
    assert!(!orders.has_seen(|f| f["type"] == "observeradded"));

    acked_observer(
        &mut orders,
        &mut restarted,
        stable(4, "sink::orders"),
        "orders::create",
    )
    .await;
}

/// An in-process registration hook that accepts every observer. Armed with
/// [`HookGate::hold_next`], it holds its next call until
/// [`HookGate::release`].
struct HookGate {
    hold: std::sync::Arc<std::sync::atomic::AtomicBool>,
    entered: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
}

impl HookGate {
    fn install(t: &TestEngine, id: &str) -> Self {
        use iii::engine::{EngineTrait, Handler, RegisterFunctionRequest};
        use iii::function::FunctionResult;
        let gate = Self {
            hold: Default::default(),
            entered: Default::default(),
            release: Default::default(),
        };
        let (hold, entered, release) = (
            gate.hold.clone(),
            gate.entered.clone(),
            gate.release.clone(),
        );
        t.engine.register_function_handler(
            RegisterFunctionRequest {
                function_id: id.to_string(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
            Handler::new(move |_input: Value| {
                let (hold, entered, release) = (hold.clone(), entered.clone(), release.clone());
                async move {
                    if hold.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        entered.notify_one();
                        release.notified().await;
                    }
                    FunctionResult::Success(Some(json!({})))
                }
            }),
        );
        gate
    }

    fn hold_next(&self) {
        self.hold.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Waits until the held call has entered the hook.
    async fn entered(&self) {
        tokio::time::timeout(observe_support::WAIT, self.entered.notified())
            .await
            .expect("the registration hook was never called");
    }

    fn release(&self) {
        self.release.notify_one();
    }
}

/// The suspended observer keeps its id while the RBAC registration hook
/// runs for the restarted worker's `observe` (decision 51): another
/// worker's `observe` meanwhile gets `OBSERVER_ID_CONFLICT`, and the
/// restarted worker's observer replaces the suspended one once the hook
/// answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_suspended_observer_keeps_its_id_while_the_registration_hook_runs() {
    let rbac = json!({
        "auth_function_id": "test::auth",
        "on_observer_registration_function_id": "test::hook",
        "expose_functions": ["match(\"api::*\")", "match(\"engine::*\")"]
    });
    let t = spawn_engine_with(ObserversConfig::default(), Some(rbac)).await;
    // One principal for every connection: the replacement needs the same one.
    in_process(
        &t.engine,
        "test::auth",
        |_| json!({ "context": { "tenant": "acme" } }),
    );
    let gate = HookGate::install(&t, "test::hook");
    let (mut orders, _) = owner(&t, "orders", &["api::orders"]).await;
    let _sink = host(&t, "sink", &["api::sink"]).await;
    let frame = |generation: u64| {
        let mut frame = observer(
            "obs-stable",
            json!({ "function_id": "api::orders" }),
            "api::sink",
        );
        frame["metadata"] = json!({ "generation": generation });
        frame
    };
    let mut watcher = connect(&t, "watcher", true).await;
    acked_observer(&mut orders, &mut watcher, frame(1), "api::orders").await;
    watcher.disconnect().await;
    removed(&mut orders, "obs-stable").await;

    let mut restarted = connect(&t, "watcher", true).await;
    let mut other = connect(&t, "other", true).await;
    gate.hold_next();
    let mut held = frame(2);
    held["type"] = json!("observe");
    restarted.send(held).await;
    gate.entered().await;
    assert_eq!(state(&t, "obs-stable"), Some(ObserverState::Suspended));
    let taken = other.observe(frame(3)).await;
    assert_eq!(taken["error"]["code"], "OBSERVER_ID_CONFLICT", "{taken}");
    assert_eq!(state(&t, "obs-stable"), Some(ObserverState::Suspended));

    gate.release();
    let result = restarted
        .expect("observeresult", |f| {
            f["type"] == "observeresult" && f["id"] == "obs-stable"
        })
        .await;
    assert_eq!(result["state"], "pending", "{result}");
    let announced = added(&mut orders, "obs-stable").await;
    ack(
        &mut orders,
        "api::orders",
        "obs-stable",
        &announced["revision"],
    )
    .await;
    restarted.state_becomes("obs-stable", "active").await;
}

/// Only a `suspended` observer is replaced (decision 51). An observer its
/// host rejected is in `error`, and keeps its id while its worker is away,
/// from that worker too, until the grace period ends.
#[tokio::test]
async fn an_observer_in_error_keeps_its_id_until_the_grace_period_ends() {
    let t = spawn_engine(ObserversConfig {
        observer_grace_ms: 1_500,
        ..ObserversConfig::default()
    })
    .await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let _sink = host(&t, "sink", &["sink::orders"]).await;
    let mut watcher = connect(&t, "watcher", true).await;
    let created = watcher.observe(stable(1, "sink::orders")).await;
    assert_eq!(created["state"], "pending", "{created}");
    let announced = added(&mut orders, "obs-stable").await;
    reject(
        &mut orders,
        "orders::create",
        "obs-stable",
        &announced["revision"],
        "UNSUPPORTED_FILTER",
    )
    .await;
    watcher.state_becomes("obs-stable", "error").await;
    leave(&t, watcher).await;

    let mut restarted = connect(&t, "watcher", true).await;
    let refused = restarted.observe(stable(2, "sink::orders")).await;
    assert_eq!(
        refused["error"]["code"], "OBSERVER_ID_CONFLICT",
        "{refused}"
    );
    assert_eq!(state(&t, "obs-stable"), Some(ObserverState::Error));

    assert!(
        eventually(|| state(&t, "obs-stable").is_none()).await,
        "the grace period never ended"
    );
    acked_observer(
        &mut orders,
        &mut restarted,
        stable(3, "sink::orders"),
        "orders::create",
    )
    .await;
}

/// The observer a restarted worker replaces leaves the function's count as
/// the new one joins: at `observers.max_per_function` the replacement is
/// accepted.
#[tokio::test]
async fn a_replacement_at_the_function_limit_is_accepted() {
    let t = spawn_engine(ObserversConfig {
        max_per_function: 1,
        ..ObserversConfig::default()
    })
    .await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let _sink = host(&t, "sink", &["sink::orders"]).await;
    let mut watcher = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut watcher,
        stable(1, "sink::orders"),
        "orders::create",
    )
    .await;
    watcher.disconnect().await;
    removed(&mut orders, "obs-stable").await;

    let mut restarted = connect(&t, "watcher", true).await;
    acked_observer(
        &mut orders,
        &mut restarted,
        stable(2, "sink::orders"),
        "orders::create",
    )
    .await;
}

#[tokio::test]
async fn an_owner_without_observe_v1_hears_nothing() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut legacy = connect(&t, "legacy", false).await;
    legacy.register_function("legacy::fn").await;
    registered(&t.engine, "default", "legacy::fn").await;
    let mut sink = host(&t, "sink", &["sink::legacy"]).await;
    sink.observe_active(observer(
        "obs",
        json!({ "function_id": "legacy::fn" }),
        "sink::legacy",
    ))
    .await;
    sink.send(json!({ "type": "unobserve", "id": "obs" })).await;
    sink.state_becomes("obs", "disposed").await;
    get(&mut legacy, "barrier").await;
    assert!(!legacy.has_seen(|f| f["type"] == "observerremoved" || f["type"] == "observeradded"));
}

/// Revisions never go back within an engine's lifetime, even when the
/// function had no observers left while its owner was away.
#[tokio::test]
async fn revisions_continue_across_an_owner_reconnect_with_no_observers() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    acked_observer(
        &mut orders,
        &mut sink,
        observer(
            "obs",
            json!({ "function_id": "orders::create" }),
            "sink::orders",
        ),
        "orders::create",
    )
    .await;
    sink.send(json!({ "type": "unobserve", "id": "obs" })).await;
    assert_eq!(removed(&mut orders, "obs").await["revision"], 3);

    orders.disconnect().await;
    assert!(
        eventually(|| t
            .engine
            .functions
            .get("default", "orders::create")
            .is_none())
        .await
    );
    let (_orders, announced) = owner(&t, "orders-2", &["orders::create"]).await;
    assert_eq!(announced[0]["revision"], 4, "{}", announced[0]);
}

/// A registration is announced once, however many paths try (the late
/// features hook racing the drain of the registration it catches up on).
#[tokio::test]
async fn a_registration_is_announced_once() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let worker = t
        .engine
        .worker_registry
        .get_worker(&orders.worker_id)
        .unwrap();
    t.engine
        .observers
        .function_registered(&t.engine, &worker, "default", "orders::create");
    t.engine
        .observers
        .features_declared_late(&t.engine, &worker, "default")
        .await;
    get(&mut orders, "barrier").await;
    assert!(!orders.has_seen(|f| f["type"] == "functionregistered"));
}

/// The owner re-registering its function announces the observer again, with
/// a fresh ack timeout: the first announcement's timer does not fail it.
#[tokio::test]
async fn a_re_announcement_restarts_the_ack_timeout() {
    let timeout = 4_000;
    let t = spawn_engine(ObserversConfig {
        owner_ack_timeout_ms: timeout,
        ..ObserversConfig::default()
    })
    .await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut sink = host(&t, "sink", &["sink::orders"]).await;
    sink.observe(observer(
        "obs",
        json!({ "function_id": "orders::create" }),
        "sink::orders",
    ))
    .await;
    added(&mut orders, "obs").await;
    // Re-registered at a fifth of the first announcement's timeout; checked
    // a tenth of it past that deadline, a tenth before the second's.
    tokio::time::sleep(std::time::Duration::from_millis(timeout / 5)).await;
    orders.register_function("orders::create").await;
    let again = function_registered(&mut orders, "orders::create").await;
    assert_eq!(again["observers"][0]["id"], "obs");

    // Past the first announcement's deadline: still waiting for the second.
    tokio::time::sleep(std::time::Duration::from_millis(timeout * 9 / 10)).await;
    assert_eq!(state(&t, "obs"), Some(ObserverState::Pending));
    ack(&mut orders, "orders::create", "obs", &again["revision"]).await;
    sink.state_becomes("obs", "active").await;
}

#[tokio::test]
async fn reports_apply_capture_for_auto_functions_and_count_invalid_items() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut orders, _) = owner(&t, "orders", &["orders::create"]).await;
    // The observing worker runs a current SDK (decision 60).
    let mut sink = host_with(&t, "sink", OBSERVE_CAPTURE, &["sink::errors"]).await;
    acked_observer(
        &mut orders,
        &mut sink,
        observer(
            "obs-errors",
            json!({ "function_id": "orders::create", "capture": ["error", "caller"] }),
            "sink::errors",
        ),
        "orders::create",
    )
    .await;

    orders
        .send(report(vec![
            item("orders::create", &["obs-errors"], "success"),
            item("orders::create", &["obs-errors"], "paused"),
        ]))
        .await;
    let info = get(&mut orders, "obs-errors").await;
    assert_eq!(
        info["fires"], 0,
        "capturing error without input or output does not take a success"
    );
    assert_eq!(info["dropped"]["INVALID_REPORT"], 1, "{info}");

    let mut failed = item("orders::create", &["obs-errors"], "error");
    failed["error"] = json!({ "code": "E", "message": "boom" });
    failed["caller"] = json!({
        "function_id": "orders::local",
        "parent": { "worker_name": "billing", "function_id": "billing::close" }
    });
    orders.send(report(vec![failed])).await;
    let activation = sink.invoked("sink::errors").await;
    assert_eq!(activation["data"]["status"], "error");
    assert_eq!(
        activation["data"]["caller"]["parent"],
        json!({ "worker_name": "billing", "function_id": "billing::close" }),
        "caller.parent passes through"
    );
    sink.reply(&activation, Value::Null).await;
}

#[tokio::test]
async fn observer_call_policy_and_target_failures() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut http = http_owner(&t).await;
    let mut users = host(&t, "users", &["users::get"]).await;
    let mut frame = route("once", "/once", "users::get");
    frame["max_fires"] = json!(1);
    users.observe_active(frame).await;
    let mut frame = route("brief", "/brief", "users::get");
    frame["expires_in_ms"] = json!(100);
    users.observe_active(frame).await;
    users
        .observe_active(route("route", "/users/:id", "users::get"))
        .await;
    let fields = |id: &str| json!({ "activation": { "observer_id": id } });

    // max_fires: the one call goes through, and the observer is gone.
    let call = http
        .call_with("users::get", json!({}), fields("once"))
        .await;
    let delivered = users.invoked("users::get").await;
    users.reply(&delivered, json!("once")).await;
    assert_eq!(http.result(call).await["result"], "once");
    users.state_becomes("once", "disposed").await;
    let call = http
        .call_with("users::get", json!({}), fields("once"))
        .await;
    assert_eq!(
        http.result(call).await["error"]["code"],
        "OBSERVER_NOT_FOUND"
    );

    // expires_in_ms
    users.state_becomes("brief", "disposed").await;
    let call = http
        .call_with("users::get", json!({}), fields("brief"))
        .await;
    assert_eq!(
        http.result(call).await["error"]["code"],
        "OBSERVER_NOT_FOUND"
    );

    // The target answers with an error: the host gets it, counted.
    let call = http
        .call_with(
            "users::get",
            json!({}),
            json!({
                "activation": { "observer_id": "route" },
                "caller": {
                    "function_id": "http::on-request",
                    "parent": { "worker_name": "edge", "function_id": "edge::accept" }
                }
            }),
        )
        .await;
    let delivered = users.invoked("users::get").await;
    assert_eq!(
        delivered["caller"]["parent"],
        json!({ "worker_name": "edge", "function_id": "edge::accept" }),
        "caller.parent passes through a call through an observer"
    );
    users
        .reply_error(&delivered, "NOT_FOUND", "no such user")
        .await;
    assert_eq!(http.result(call).await["error"]["code"], "NOT_FOUND");

    // The target goes away mid-call.
    let call = http
        .call_with("users::get", json!({}), fields("route"))
        .await;
    users.invoked("users::get").await;
    users.disconnect().await;
    let answer = http.result(call).await;
    assert!(answer["error"]["code"].is_string(), "{answer}");
    let info = get(&mut http, "route").await;
    assert_eq!(info["activation_failures"]["TARGET_ERROR"], 1, "{info}");
    assert_eq!(
        info["activation_failures"]["TARGET_UNAVAILABLE"], 1,
        "{info}"
    );
}

/// The host going away while its call through an observer waits frees the
/// slot, and is not counted against the target.
#[tokio::test]
async fn a_host_leaving_mid_call_frees_the_slot() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let http = http_owner(&t).await;
    let mut users = host(&t, "users", &["users::get"]).await;
    let mut frame = route("route", "/users/:id", "users::get");
    frame["max_in_flight"] = json!(1);
    users.observe_active(frame).await;

    let mut http = http;
    http.call_with(
        "users::get",
        json!({ "n": 1 }),
        json!({ "activation": { "observer_id": "route" } }),
    )
    .await;
    let stranded = users.invoked("users::get").await;
    http.disconnect().await;
    users.state_becomes("route", "pending").await;
    assert!(
        eventually(|| t.engine.observers.in_flight("route") == Some((0, 0))).await,
        "the slot is free"
    );

    let mut http = http_owner(&t).await;
    users.state_becomes("route", "active").await;
    let call = http
        .call_with(
            "users::get",
            json!({ "n": 2 }),
            json!({ "activation": { "observer_id": "route" } }),
        )
        .await;
    let delivered = users.invoked("users::get").await;
    assert_eq!(delivered["data"]["n"], 2);
    users.reply(&delivered, json!(2)).await;
    assert_eq!(http.result(call).await["result"], 2);
    users.reply(&stranded, json!(1)).await;
    let info = get(&mut http, "route").await;
    assert!(
        info["activation_failures"]
            .get("TARGET_UNAVAILABLE")
            .is_none(),
        "{info}"
    );
}

/// A call through an observer with `action: void` gets no answer, and leaves
/// nothing tracked on the host's connection.
#[tokio::test]
async fn a_void_call_through_an_observer_leaves_no_invocation_behind() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut http = http_owner(&t).await;
    let mut users = host(&t, "users", &["users::get"]).await;
    users
        .observe_active(route("route", "/users/:id", "users::get"))
        .await;
    http.call_with(
        "users::get",
        json!({}),
        json!({ "activation": { "observer_id": "route" }, "action": { "type": "void" } }),
    )
    .await;
    let delivered = users.invoked("users::get").await;
    users.reply(&delivered, json!("ignored")).await;
    let owner = t
        .engine
        .worker_registry
        .get_worker(&http.worker_id)
        .unwrap();
    let mut empty = false;
    for _ in 0..2_500 {
        if owner.invocation_count().await == 0 {
            empty = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    assert!(empty, "the host's connection still tracks the call");
    get(&mut http, "barrier").await;
    assert!(!http.has_seen(|f| f["type"] == "invocationresult" && f["result"] == "ignored"));
}

/// Only the function's owner is announced to, whoever asks.
#[tokio::test]
async fn only_the_owner_is_announced_to() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let (_orders, _) = owner(&t, "orders", &["orders::create"]).await;
    let mut rival = connect(&t, "rival", true).await;
    let rival_worker = t
        .engine
        .worker_registry
        .get_worker(&rival.worker_id)
        .unwrap();
    t.engine
        .observers
        .function_registered(&t.engine, &rival_worker, "default", "orders::create");
    get(&mut rival, "barrier").await;
    assert!(!rival.has_seen(|f| f["type"] == "functionregistered"));
}

#[tokio::test]
async fn local_invocation_counts_saturate() {
    use iii::workers::observability::metrics::get_metrics_accumulator;

    let t = spawn_engine(ObserversConfig::default()).await;
    let (mut owner, _) = owner(&t, "stats", &["saturating::fn"]).await;
    for _ in 0..2 {
        owner
            .send(json!({
                "type": "localinvocationstats",
                "window_ms": 10_000,
                "functions": [{ "function_id": "saturating::fn", "count": u64::MAX }],
                "dropped_reports": [
                    { "function_id": "saturating::fn", "reason": "made_up", "count": u64::MAX }
                ]
            }))
            .await;
    }
    get(&mut owner, "barrier").await;
    assert_eq!(
        get_metrics_accumulator().get_function_count("saturating::fn"),
        Some(u64::MAX)
    );
}

/// A private function's calls are what its observers observe, stamped with
/// its host's identity: only the host calls it, or anyone could forge them.
/// Other functions are not restricted.
#[tokio::test]
async fn only_the_host_calls_a_private_function() {
    use iii::engine::EngineTrait;

    let t = spawn_engine(ObserversConfig::default()).await;
    let mut http = http_owner(&t).await;
    let mut other = connect(&t, "other", true).await;

    let call = other
        .call("http::on-request", json!({ "path": "/forged" }))
        .await;
    let refused = other.result(call).await;
    assert_eq!(refused["error"]["code"], "FORBIDDEN", "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("private")
    );
    let refused = t
        .engine
        .call(
            iii::engine::Cause::unknown(),
            "http::on-request",
            json!({ "path": "/engine" }),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, "FORBIDDEN", "the engine itself too");

    // Its host, calling itself remotely.
    let call = http.call("http::on-request", json!({ "path": "/" })).await;
    http.serve("http::on-request", json!({ "status_code": 200 }))
        .await;
    assert_eq!(
        http.result(call).await["result"],
        json!({ "status_code": 200 })
    );

    // A function that is not private: anyone.
    let call = other.call("http::auto", json!({})).await;
    http.serve("http::auto", json!("auto")).await;
    assert_eq!(other.result(call).await["result"], "auto");
    assert!(!http.has_seen(|f| f["type"] == "invokefunction" && f["data"]["path"] == "/forged"));
}

/// A private function cannot be an observer's target: every activation would
/// be refused. Refused at `observe`, and when the target registers as private
/// later.
#[tokio::test]
async fn a_private_function_is_no_target() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let _http = http_owner(&t).await;
    let _orders = host(&t, "orders", &["orders::create"]).await;
    let mut watcher = connect(&t, "watcher", true).await;
    let refused = watcher
        .observe(observer(
            "into-http",
            json!({ "function_id": "orders::create" }),
            "http::on-request",
        ))
        .await;
    assert_eq!(refused["error"]["code"], "FORBIDDEN", "{refused}");

    let pending = watcher
        .observe(observer(
            "into-later",
            json!({ "function_id": "orders::create" }),
            "late::router",
        ))
        .await;
    assert_eq!(pending["state"], "pending");
    let mut late = connect(&t, "late", true).await;
    late.register_function_with(json!({
        "type": "registerfunction",
        "id": "late::router",
        "private": true
    }))
    .await;
    let error = watcher.state_becomes("into-later", "error").await;
    assert_eq!(error["reason"]["code"], "FORBIDDEN");
}

/// The host-only rule holds for a fire-and-forget call too.
#[tokio::test]
async fn a_void_call_cannot_reach_a_private_function() {
    let t = spawn_engine(ObserversConfig::default()).await;
    let mut http = http_owner(&t).await;
    let mut other = connect(&t, "other", true).await;
    other
        .send(json!({
            "type": "invokefunction",
            "function_id": "http::on-request",
            "data": { "path": "/void" },
            "action": { "type": "void" }
        }))
        .await;

    // The void call was handled before `other`'s later call; neither reached
    // the host.
    let call = other
        .call("http::on-request", json!({ "path": "/after" }))
        .await;
    assert_eq!(other.result(call).await["error"]["code"], "FORBIDDEN");
    get(&mut http, "barrier").await;
    assert!(
        !http.has_seen(|f| f["type"] == "invokefunction" && f["function_id"] == "http::on-request")
    );
}

/// A host without `observe.capture` (0.25, and an rc host that declared
/// `observe.v2` only) decides the outcomes that fire from `on` alone: its
/// announcements carry the `on` each observer's capture implies
/// (deprecated). A host with `observe.capture` gets none. Every host gets
/// `fires_on` (decision 61).
#[tokio::test]
async fn a_host_without_observe_capture_is_told_the_on_each_observer_fires_on() {
    let t = spawn_engine(ObserversConfig::default()).await;
    // The observing worker runs a current SDK (decision 60).
    let mut watcher = connect_with(&t, "watcher", OBSERVE_CAPTURE).await;
    let capture_host: &[&str] = &[
        "observe.v1",
        "observe.v2",
        "observe.capture",
        "local-dispatch.v1",
    ];
    for (name, features, reads_fires_on) in [
        ("legacy", OBSERVE_V1, false),
        ("rc", OBSERVE_V2, false),
        ("modern", capture_host, true),
    ] {
        let mut host = connect_with(&t, name, features).await;
        let function = format!("{name}::charge");
        host.register_function(&function).await;
        registered(&t.engine, "default", &function).await;
        for (kind, capture, on, fires_on) in [
            (
                "errors",
                json!(["error", "caller"]),
                Some("error"),
                json!(["error"]),
            ),
            (
                "both",
                json!(["input", "error"]),
                Some("complete"),
                json!(["success", "error"]),
            ),
            ("success", json!(["input"]), None, json!(["success"])),
        ] {
            let id = format!("{name}-{kind}");
            watcher
                .observe(json!({
                    "id": id,
                    "source": { "function_id": function, "capture": capture },
                    "target": { "function_id": "sink::x" }
                }))
                .await;
            let added = host
                .expect("observeradded", |f| {
                    f["type"] == "observeradded" && f["observer"]["id"] == id.as_str()
                })
                .await;
            assert_eq!(added["observer"]["fires_on"], fires_on, "{name}: {added}");
            let want = if reads_fires_on { None } else { on };
            assert_eq!(
                added["observer"].get("on").and_then(Value::as_str),
                want,
                "{name}: {added}"
            );
        }
    }
}
