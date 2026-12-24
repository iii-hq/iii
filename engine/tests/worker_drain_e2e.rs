//! `engine::workers::drain`: a connection inside a pod that is leaving (the
//! platform's shim) drains the pod's other connections, those through a
//! `worker_name_conflict: share` listener with its source IP and principal.
//! The pods are told apart by binding each client to its own loopback
//! address (127.0.0.2, 127.0.0.3).

mod observe_support;

use std::{
    net::{IpAddr, Ipv4Addr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use observe_support::{
    Client, OBSERVE_V2, Setup, TestEngine, connect, connect_from, connect_with, eventually,
    in_process, registered, spawn,
};
use serde_json::{Value, json};

const POD_A: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
const POD_B: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));
const POD_C: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 4));

async fn engine_with(conflict: &str, rbac: Option<Value>) -> TestEngine {
    spawn(Setup {
        worker_manager: Some(json!({ "worker_name_conflict": conflict })),
        rbac,
        ..Setup::default()
    })
    .await
}

async fn engine() -> TestEngine {
    engine_with("share", None).await
}

fn replicas(t: &TestEngine, function_id: &str) -> usize {
    t.engine.function_replicas("default", function_id)
}

/// A replica of `orders` in `pod`, hosting `functions`.
async fn replica_in(t: &TestEngine, pod: IpAddr, functions: &[&str]) -> Client {
    let mut replica = connect_from(t, "orders", OBSERVE_V2, pod, "").await;
    for function in functions {
        replica.register_function(function).await;
        registered(&t.engine, "default", function).await;
    }
    replica
}

/// The pod's shim: another connection from `pod`.
async fn shim_in(t: &TestEngine, pod: IpAddr) -> Client {
    connect_from(t, "shim", &[], pod, "").await
}

async fn drain(shim: &mut Client, args: Value) -> Value {
    let id = shim.call("engine::workers::drain", args).await;
    shim.result(id).await
}

/// Whether the `orders::create` call just made reached pod A rather than
/// pod B (whose earlier calls the test took out of its frames).
async fn reaches_a(a: &mut Client, b: &mut Client) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if a.has_seen(invoke_of("orders::create")) {
                return true;
            }
            if b.has_seen(invoke_of("orders::create")) {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the call reached no pod")
}

fn invoke_of(function_id: &'static str) -> impl Fn(&Value) -> bool {
    move |f| f["type"] == "invokefunction" && f["function_id"] == function_id
}

/// Before: a pod leaving with replicas elsewhere failed the calls it held,
/// or got new ones until it closed (no drain in an older SDK). Now its
/// shim drains it: new calls go to the other pod, the call it holds is
/// answered, and the drain returns once nothing is in flight.
#[tokio::test]
async fn a_drained_pod_gets_no_new_call_and_answers_the_one_it_holds() {
    let t = engine().await;
    let mut a = replica_in(&t, POD_A, &["orders::create"]).await;
    let mut b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let mut caller = connect(&t, "caller", true).await;
    // A call held by pod A.
    let held_call = loop {
        let id = caller.call("orders::create", json!({})).await;
        if reaches_a(&mut a, &mut b).await {
            break (id, a.invoked("orders::create").await);
        }
        b.serve("orders::create", json!("b")).await;
        caller.result(id).await;
    };

    let mut shim = shim_in(&t, POD_A).await;
    let drain_id = shim
        .call("engine::workers::drain", json!({ "timeout_ms": 5000 }))
        .await;
    assert!(eventually(|| t.engine.drains_waiting() == 1).await);
    assert!(t.engine.is_draining(a.worker_id));
    assert_eq!(
        t.engine.function_owner("default", "orders::create"),
        Some(b.worker_id),
        "pod B hosts the function"
    );
    for n in 0..6 {
        let id = caller.call("orders::create", json!({ "n": n })).await;
        b.serve("orders::create", json!(n)).await;
        assert_eq!(caller.result(id).await["result"], n);
    }
    assert!(
        !a.has_seen(invoke_of("orders::create")),
        "a new call reached the drained pod"
    );
    assert!(
        !shim.has_seen(|f| f["type"] == "invocationresult"),
        "the drain returned with a call in flight"
    );

    a.reply(&held_call.1, json!("held")).await;
    assert_eq!(caller.result(held_call.0).await["result"], "held");
    let report = shim.result(drain_id).await;
    assert_eq!(
        report["result"],
        json!({ "connections": 1, "released": 1, "kept": 0, "in_flight_left": 0 }),
        "{report}"
    );
}

/// A function only the pod hosts keeps being served by it (`kept`); one
/// another pod hosts too goes to that pod (`released`). Draining again
/// releases nothing more.
#[tokio::test]
async fn a_drained_pod_keeps_what_only_it_hosts_and_drains_once() {
    let t = engine().await;
    let mut a = replica_in(&t, POD_A, &["orders::create", "orders::audit"]).await;
    let _b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let mut shim = shim_in(&t, POD_A).await;

    let report = drain(&mut shim, json!({ "timeout_ms": 1000 })).await;
    assert_eq!(
        report["result"],
        json!({ "connections": 1, "released": 1, "kept": 1, "in_flight_left": 0 }),
        "{report}"
    );
    let mut caller = connect(&t, "caller", true).await;
    let id = caller.call("orders::audit", json!({})).await;
    a.serve("orders::audit", json!("kept")).await;
    assert_eq!(caller.result(id).await["result"], "kept");

    let again = drain(&mut shim, json!({ "timeout_ms": 0 })).await;
    assert_eq!(
        again["result"],
        json!({ "connections": 1, "released": 0, "kept": 1, "in_flight_left": 0 }),
        "{again}"
    );
}

/// The drain waits up to `timeout_ms` for a call nobody answers, and says
/// how many are left.
#[tokio::test]
async fn a_drain_returns_at_its_timeout_with_the_calls_left() {
    let t = engine().await;
    let mut a = replica_in(&t, POD_A, &["orders::create"]).await;
    let mut b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let mut caller = connect(&t, "caller", true).await;
    // One call at a time until one reaches pod A: those pod B gets it holds
    // unanswered, so the next goes to pod A, which ends up with one.
    loop {
        caller.call("orders::create", json!({})).await;
        if reaches_a(&mut a, &mut b).await {
            break;
        }
        b.invoked("orders::create").await;
    }
    let mut shim = shim_in(&t, POD_A).await;
    let started = std::time::Instant::now();
    let report = drain(&mut shim, json!({ "timeout_ms": 300 })).await;
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert_eq!(report["result"]["in_flight_left"], 1, "{report}");
}

/// A drained replica that registers a function another pod hosts joins its
/// replicas last: no call while another takes it, and calls once the drain
/// expires. Before, it was refused, and hosted it only once every other
/// host had left.
#[tokio::test]
async fn a_drained_replica_joins_another_function_last() {
    let t = engine().await;
    let mut a = replica_in(&t, POD_A, &["orders::create"]).await;
    let mut b = replica_in(&t, POD_B, &["orders::create", "orders::other"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let mut shim = shim_in(&t, POD_A).await;
    drain(&mut shim, json!({ "timeout_ms": 0 })).await;

    a.register_function("orders::other").await;
    assert!(eventually(|| replicas(&t, "orders::other") == 2).await);
    assert!(!a.has_seen(|f| f["type"] == "registrationrejected"));
    let mut caller = connect(&t, "caller", true).await;
    let id = caller.call("orders::other", json!({})).await;
    b.serve("orders::other", json!("b")).await;
    assert_eq!(caller.result(id).await["result"], "b");
    assert!(!a.has_seen(invoke_of("orders::other")));
}

/// The observers a drained replica shares go to a replica of another pod.
#[tokio::test]
async fn a_drained_replica_hands_its_shared_observers_over() {
    let t = engine().await;
    let mut cron = connect(&t, "cron", true).await;
    cron.register_function_with(json!({
        "type": "registerfunction",
        "id": "cron::on-tick",
        "args_format": { "type": "object" },
    }))
    .await;
    registered(&t.engine, "default", "cron::on-tick").await;
    let observe = |id: &str| {
        json!({
            "id": id,
            "source": { "function_id": "cron::on-tick", "args": { "expression": "0 * * * * * *" } },
            "target": { "function_id": "orders::tick" },
        })
    };
    let mut a = replica_in(&t, POD_A, &["orders::tick"]).await;
    let mut b = replica_in(&t, POD_B, &["orders::tick"]).await;
    a.observe_active(observe("tick-a")).await;
    b.observe_active(observe("tick-b")).await;
    assert_eq!(t.engine.observer_owners("tick-a").len(), 2);

    assert_eq!(t.engine.observer_host("tick-a"), Some(a.worker_id));

    let mut shim = shim_in(&t, POD_A).await;
    drain(&mut shim, json!({ "timeout_ms": 0 })).await;
    assert_eq!(t.engine.observer_host("tick-a"), Some(b.worker_id));
    assert_eq!(
        t.engine.observer_owners("tick-a").len(),
        2,
        "pod A still shares it, should pod B leave first"
    );
    assert_eq!(
        t.engine.observers.get("tick-a").map(|o| o.state()),
        Some(iii::protocol::ObserverState::Active)
    );

    // One tick, one run of the shared observer, on pod B.
    let tick = cron.call("cron::on-tick", json!({ "at": 1 })).await;
    cron.serve("cron::on-tick", json!({ "at": 1 })).await;
    cron.result(tick).await;
    b.serve("orders::tick", json!(null)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!b.has_seen(invoke_of("orders::tick")), "the tick ran twice");
    assert!(
        !a.has_seen(invoke_of("orders::tick")),
        "the drained pod ran it"
    );
}

/// Another principal on the same IP, and connections of `wait` and
/// `reject` listeners, are not drained.
#[tokio::test]
async fn a_drain_leaves_another_principal_and_other_listeners_alone() {
    let t = engine_with(
        "share",
        Some(json!({
            "auth_function_id": "test::auth",
            "expose_functions": ["match(\"orders::*\")", "match(\"engine::*\")"]
        })),
    )
    .await;
    in_process(
        &t.engine,
        "test::auth",
        |input| match input["query_params"]["user"].as_array() {
            Some(user) => json!({ "context": { "user": user } }),
            None => json!({}),
        },
    );
    let mut alice = connect_from(&t, "orders", OBSERVE_V2, POD_A, "user=alice").await;
    alice.register_function("orders::create").await;
    registered(&t.engine, "default", "orders::create").await;
    let mut mallory = connect_from(&t, "billing", OBSERVE_V2, POD_A, "user=mallory").await;
    mallory.register_function("orders::bill").await;
    registered(&t.engine, "default", "orders::bill").await;
    let mut shim = connect_from(&t, "shim", &[], POD_A, "user=alice").await;
    let report = drain(&mut shim, json!({ "timeout_ms": 0 })).await;
    assert_eq!(report["result"]["connections"], 1, "{report}");
    assert_eq!(
        report["result"]["kept"], 1,
        "only alice's function: {report}"
    );

    for conflict in ["wait", "reject"] {
        let t = engine_with(conflict, None).await;
        let mut worker = connect_from(&t, "orders", OBSERVE_V2, POD_A, "").await;
        worker.register_function("orders::create").await;
        registered(&t.engine, "default", "orders::create").await;
        let mut shim = connect_from(&t, "shim", &[], POD_A, "").await;
        let report = drain(&mut shim, json!({ "timeout_ms": 0 })).await;
        assert_eq!(
            report["result"],
            json!({ "connections": 0, "released": 0, "kept": 0, "in_flight_left": 0 }),
            "{conflict}: {report}"
        );
    }
}

/// The caller is the connection that made the call, never one the payload
/// names.
#[tokio::test]
async fn a_drain_cannot_be_made_in_another_connections_name() {
    let t = engine().await;
    let _a = replica_in(&t, POD_A, &["orders::create"]).await;
    let _b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let victim = shim_in(&t, POD_A).await;
    let mut caller = shim_in(&t, POD_B).await;
    let victim = victim.worker_id.to_string();

    let answer = drain(
        &mut caller,
        json!({ "_caller_worker_id": victim, "timeout_ms": 0 }),
    )
    .await;
    assert_eq!(
        answer["result"]["released"], 1,
        "the caller's own pod: {answer}"
    );
    assert!(
        !t.engine.is_draining(_a.worker_id),
        "pod A's replica was drained"
    );
    assert!(
        t.engine
            .function_owner("default", "orders::create")
            .is_some_and(|owner| owner == _a.worker_id),
        "pod A no longer hosts the function"
    );
}

/// `timeout_ms` out of range, or a call with no worker connection behind
/// it, is refused.
#[tokio::test]
async fn a_drain_refuses_bad_args_and_callers_without_a_connection() {
    let t = engine().await;
    let mut shim = shim_in(&t, POD_A).await;
    for bad in [json!(1.5), json!(-1), json!(600_001), json!("10")] {
        let report = drain(&mut shim, json!({ "timeout_ms": bad })).await;
        assert_eq!(
            report["error"]["code"], "INVALID_ARGUMENTS",
            "{bad}: {report}"
        );
    }
    use iii::engine::EngineTrait;
    let in_process = t.engine.call("engine::workers::drain", json!({})).await;
    assert!(
        matches!(&in_process, Err(error) if error.code == "NO_CALLER_CONNECTION"),
        "{in_process:?}"
    );
}

/// What a [`serving`] replica is doing.
#[derive(Default)]
struct Serving {
    /// Calls it holds now.
    busy: AtomicUsize,
    /// Calls it answered.
    served: AtomicUsize,
}

/// A replica that serves every call of `function_id` it gets, `latency`
/// each, until `stop`; hands the client back.
fn serving(
    mut replica: Client,
    function_id: &'static str,
    latency: Duration,
    stop: Arc<AtomicBool>,
    counts: Arc<Serving>,
) -> tokio::task::JoinHandle<Client> {
    tokio::spawn(async move {
        loop {
            if replica.has_seen(invoke_of(function_id)) {
                let invoke = replica.invoked(function_id).await;
                counts.busy.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(latency).await;
                replica.reply(&invoke, json!("ok")).await;
                counts.busy.fetch_sub(1, Ordering::SeqCst);
                counts.served.fetch_add(1, Ordering::SeqCst);
            } else if stop.load(Ordering::SeqCst) {
                return replica;
            } else {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    })
}

/// Under steady load, a pod whose workers never drain (an older SDK) is
/// drained by its shim while it holds a call, then closes: no call fails,
/// and the call it held is answered before the drain returns. Before, the
/// calls it held when it closed failed with `invocation_stopped`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_drained_under_load_then_closed_loses_no_call() {
    let t = engine().await;
    let a = replica_in(&t, POD_A, &["orders::create"]).await;
    let b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let (stop_a, stop_b) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (pod_a, pod_b) = (Arc::new(Serving::default()), Arc::new(Serving::default()));
    let a = serving(
        a,
        "orders::create",
        Duration::from_millis(30),
        stop_a.clone(),
        pod_a.clone(),
    );
    let b = serving(
        b,
        "orders::create",
        Duration::from_millis(5),
        stop_b.clone(),
        pod_b.clone(),
    );

    let failed = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));
    let mut callers = Vec::new();
    for _ in 0..3 {
        let mut caller = connect_with(&t, "caller", &[]).await;
        let (failed, done) = (failed.clone(), done.clone());
        callers.push(tokio::spawn(async move {
            for n in 0..60 {
                let id = caller.call("orders::create", json!({ "n": n })).await;
                if caller
                    .result(id)
                    .await
                    .get("error")
                    .is_some_and(|e| !e.is_null())
                {
                    failed.fetch_add(1, Ordering::SeqCst);
                }
                done.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }
    while done.load(Ordering::SeqCst) < 40 || pod_a.busy.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let served_before = pod_a.served.load(Ordering::SeqCst);
    let mut shim = shim_in(&t, POD_A).await;
    let report = drain(&mut shim, json!({ "timeout_ms": 5000 })).await;
    assert_eq!(
        report["result"],
        json!({ "connections": 1, "released": 1, "kept": 0, "in_flight_left": 0 }),
        "{report}"
    );
    assert!(
        pod_a.served.load(Ordering::SeqCst) > served_before,
        "the call pod A held was not answered before the drain returned"
    );
    assert_eq!(pod_a.busy.load(Ordering::SeqCst), 0);
    // The pod closes, its workers never told.
    stop_a.store(true, Ordering::SeqCst);
    a.await.unwrap().disconnect().await;
    for caller in callers {
        caller.await.unwrap();
    }
    stop_b.store(true, Ordering::SeqCst);
    b.await.unwrap();
    assert_eq!(failed.load(Ordering::SeqCst), 0, "calls failed");
    assert!(pod_b.served.load(Ordering::SeqCst) > 0);
}

/// The drained replicas of pod A that are not stopped after all (a probe
/// restarted one container of the pod) are replicas again once the drain
/// expires: `timeout_ms` plus the grace. Before, they had left their
/// functions for good.
#[tokio::test]
async fn a_drain_expires_and_a_pod_still_open_takes_calls_again() {
    let t = engine().await;
    t.engine.set_drain_grace(Duration::from_millis(300));
    let mut a = replica_in(&t, POD_A, &["orders::create"]).await;
    let mut b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let mut shim = shim_in(&t, POD_A).await;
    drain(&mut shim, json!({ "timeout_ms": 0 })).await;
    assert!(t.engine.is_draining(a.worker_id));

    assert!(
        eventually(|| !t.engine.is_draining(a.worker_id)).await,
        "the drain never expired"
    );
    // Calls pod B holds unanswered send the next one to pod A.
    let mut caller = connect(&t, "caller", true).await;
    let mut to_a = false;
    for _ in 0..3 {
        caller.call("orders::create", json!({})).await;
        if reaches_a(&mut a, &mut b).await {
            to_a = true;
            break;
        }
        b.invoked("orders::create").await;
    }
    assert!(to_a, "pod A takes no call");
}

/// A response pod A still streams (a channel it owns) keeps the drain
/// waiting: the platform's SIGTERM would cut it.
#[tokio::test]
async fn a_drain_waits_for_the_channels_its_pod_still_writes() {
    let t = engine().await;
    let mut a = replica_in(&t, POD_A, &["orders::create"]).await;
    let _b = replica_in(&t, POD_B, &["orders::create"]).await;
    let id = a.call("engine::channels::create", json!({})).await;
    assert!(a.result(id).await["result"].is_object());

    let mut shim = shim_in(&t, POD_A).await;
    let started = std::time::Instant::now();
    let report = drain(&mut shim, json!({ "timeout_ms": 300 })).await;
    assert!(started.elapsed() >= Duration::from_millis(300), "{report}");
    assert_eq!(report["result"]["in_flight_left"], 1, "{report}");
}

/// Observer `watch` of `orders::create`, made by a watcher.
async fn watched(t: &TestEngine) -> Client {
    let mut watcher = connect(t, "watcher", true).await;
    watcher.register_function("watcher::sink").await;
    registered(&t.engine, "default", "watcher::sink").await;
    watcher
        .observe_active(json!({
            "id": "watch",
            "source": { "function_id": "orders::create" },
            "target": { "function_id": "watcher::sink" },
        }))
        .await;
    watcher
}

fn hosting(function_id: &'static str) -> impl Fn(&Value) -> bool {
    move |f| f["type"] == "functionregistered" && f["id"] == function_id
}

/// A replica that joins while the host is drained hosts the function and
/// its observers. Before, it got the observed calls (the host was drained)
/// while the host kept the observers, and their activations were lost.
#[tokio::test]
async fn a_replica_joining_a_drained_host_hosts_the_function() {
    let t = engine().await;
    let _a = replica_in(&t, POD_A, &["orders::create"]).await;
    let _watcher = watched(&t).await;
    let mut shim = shim_in(&t, POD_A).await;
    let report = drain(&mut shim, json!({ "timeout_ms": 0 })).await;
    assert_eq!(report["result"]["kept"], 1, "{report}");

    let mut b = replica_in(&t, POD_B, &["orders::create"]).await;
    let id = b.worker_id;
    assert!(
        eventually(|| t.engine.function_owner("default", "orders::create") == Some(id)).await,
        "pod B does not host the function"
    );
    b.expect("functionregistered", hosting("orders::create"))
        .await;
}

/// Pod A's connections are all drained before any hands over: the host
/// passes straight to pod B. Before, it passed to the next replica of pod
/// A, about to be drained, and then on to pod B.
#[tokio::test]
async fn a_drained_pod_hands_its_functions_to_another_pod_at_once() {
    let t = engine().await;
    let _a1 = replica_in(&t, POD_A, &["orders::create"]).await;
    let mut a2 = replica_in(&t, POD_A, &["orders::create"]).await;
    let mut b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 3).await);
    let _watcher = watched(&t).await;
    let mut shim = shim_in(&t, POD_A).await;
    drain(&mut shim, json!({ "timeout_ms": 0 })).await;

    assert_eq!(
        t.engine.function_owner("default", "orders::create"),
        Some(b.worker_id)
    );
    b.expect("functionregistered", hosting("orders::create"))
        .await;
    assert!(
        !a2.has_seen(hosting("orders::create")),
        "a replica about to be drained hosted the function"
    );
}

/// A connection that comes from pod A while its drain is on (a probe
/// restarted a container, which reconnects) is drained as it registers: a
/// replica that gets a call only when no other takes it, and calls again
/// once the drain expires. Before, it joined as any replica; then it was
/// refused, and served nothing until every other host had left.
#[tokio::test]
async fn a_connection_that_comes_from_a_drained_pod_serves_once_the_drain_expires() {
    let t = engine().await;
    t.engine.set_drain_grace(Duration::from_millis(500));
    let a = replica_in(&t, POD_A, &["orders::create"]).await;
    let mut b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let mut shim = shim_in(&t, POD_A).await;
    drain(&mut shim, json!({ "timeout_ms": 0 })).await;
    a.disconnect().await;

    let mut again = connect_from(&t, "orders", OBSERVE_V2, POD_A, "").await;
    again.register_function("orders::create").await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    assert!(!again.has_seen(|f| f["type"] == "registrationrejected"));
    assert!(t.engine.is_draining(again.worker_id));
    let mut caller = connect(&t, "caller", true).await;
    let id = caller.call("orders::create", json!({})).await;
    b.serve("orders::create", json!("b")).await;
    assert_eq!(caller.result(id).await["result"], "b");

    assert!(
        eventually(|| !t.engine.is_draining(again.worker_id)).await,
        "the drain never expired"
    );
    // Calls pod B holds unanswered send the next one to the new connection.
    let mut to_again = false;
    for _ in 0..3 {
        caller.call("orders::create", json!({})).await;
        if reaches_a(&mut again, &mut b).await {
            to_again = true;
            break;
        }
        b.invoked("orders::create").await;
    }
    assert!(to_again, "the connection that came back takes no call");
}

/// The drain stops waiting once its caller is gone: nobody reads its
/// answer. Before, it waited up to `timeout_ms` (600 s at most).
#[tokio::test]
async fn a_drain_stops_waiting_when_its_caller_leaves() {
    let t = engine().await;
    let mut a = replica_in(&t, POD_A, &["orders::create"]).await;
    let mut b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let mut caller = connect(&t, "caller", true).await;
    loop {
        caller.call("orders::create", json!({})).await;
        if reaches_a(&mut a, &mut b).await {
            break;
        }
        b.invoked("orders::create").await;
    }
    let mut shim = shim_in(&t, POD_A).await;
    shim.call("engine::workers::drain", json!({ "timeout_ms": 60000 }))
        .await;
    assert!(eventually(|| t.engine.drains_waiting() == 1).await);
    shim.disconnect().await;
    assert!(
        eventually(|| t.engine.drains_waiting() == 0).await,
        "the drain still waits for a caller that left"
    );
}

/// A host or a replica registering a function again with only
/// `delivery_hooks` changed changes no function: no functions-changed, no
/// "Overwriting", no replica gained. The host still gets the registration's
/// ack (`functionregistered`, its observers announced again).
#[tokio::test]
async fn a_registration_again_with_only_delivery_hooks_changed_changes_nothing() {
    let t = engine().await;
    let mut a = replica_in(&t, POD_A, &["orders::create"]).await;
    let mut b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let changes = Arc::new(AtomicUsize::new(0));
    {
        let changes = changes.clone();
        t.engine
            .functions
            .set_change_listener(Arc::new(move |_, _: &str, id: &str| {
                if id == "orders::create" {
                    changes.fetch_add(1, Ordering::SeqCst);
                }
            }));
    }
    for replica in [&mut a, &mut b] {
        replica
            .register_function_with(json!({
                "type": "registerfunction",
                "id": "orders::create",
                "delivery_hooks": false,
            }))
            .await;
    }
    let id = b.worker_id;
    assert!(eventually(|| t.engine.declares_no_delivery_hooks(id, "orders::create")).await);
    assert_eq!(changes.load(Ordering::SeqCst), 0, "the function changed");
    assert_eq!(replicas(&t, "orders::create"), 2);
    // The first registration's ack, then this one's.
    for _ in 0..2 {
        a.expect("functionregistered", hosting("orders::create"))
            .await;
    }
    assert!(!a.has_seen(|f| f["type"] == "registrationrejected"));
    assert!(!b.has_seen(|f| f["type"] == "registrationrejected"));
}

/// Two drains of one pod at once both return, and pod B hosts.
#[tokio::test]
async fn two_drains_of_one_pod_at_once() {
    let t = engine().await;
    let _a = replica_in(&t, POD_A, &["orders::create"]).await;
    let b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let mut first = shim_in(&t, POD_A).await;
    let mut second = connect_from(&t, "shim-2", &[], POD_A, "").await;
    let one = first
        .call("engine::workers::drain", json!({ "timeout_ms": 1000 }))
        .await;
    let two = second
        .call("engine::workers::drain", json!({ "timeout_ms": 1000 }))
        .await;
    let (one, two) = (first.result(one).await, second.result(two).await);
    let released =
        one["result"]["released"].as_u64().unwrap() + two["result"]["released"].as_u64().unwrap();
    assert_eq!(released, 1, "{one} {two}");
    assert_eq!(
        t.engine.function_owner("default", "orders::create"),
        Some(b.worker_id)
    );
}

/// A drained connection that closes during the drain ends the wait, and
/// leaves pod B hosting alone.
#[tokio::test]
async fn a_drained_connection_closing_during_the_drain() {
    let t = engine().await;
    let mut a = replica_in(&t, POD_A, &["orders::create"]).await;
    let mut b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let mut caller = connect(&t, "caller", true).await;
    loop {
        caller.call("orders::create", json!({})).await;
        if reaches_a(&mut a, &mut b).await {
            break;
        }
        b.invoked("orders::create").await;
    }
    let mut shim = shim_in(&t, POD_A).await;
    let drain_id = shim
        .call("engine::workers::drain", json!({ "timeout_ms": 5000 }))
        .await;
    assert!(eventually(|| t.engine.drains_waiting() == 1).await);
    a.disconnect().await;
    let report = shim.result(drain_id).await;
    assert_eq!(report["result"]["in_flight_left"], 0, "{report}");
    assert!(eventually(|| replicas(&t, "orders::create") == 1).await);
    assert_eq!(
        t.engine.function_owner("default", "orders::create"),
        Some(b.worker_id)
    );
}

/// `engine::workers::drain` drains the caller's pod as it is called: an
/// enqueue is refused.
#[tokio::test]
async fn a_drain_is_not_enqueued() {
    let t = engine().await;
    let enqueued = Arc::new(AtomicUsize::new(0));
    {
        let enqueued = enqueued.clone();
        in_process(&t.engine, "engine::queue::enqueue", move |_| {
            enqueued.fetch_add(1, Ordering::SeqCst);
            json!({})
        });
    }
    let mut worker = shim_in(&t, POD_A).await;
    let id = worker
        .call_with(
            "engine::workers::drain",
            json!({}),
            json!({ "action": { "type": "enqueue", "queue": "q" } }),
        )
        .await;
    let answer = worker.result(id).await;
    assert_eq!(answer["error"]["code"], "enqueue_not_supported", "{answer}");
    assert_eq!(enqueued.load(Ordering::SeqCst), 0, "a call was enqueued");
}

/// Pod `pod`'s replica of the private source `orders::on-event`, as an
/// `http::on-request` is: the worker calls it with each event it gets.
async fn source_in(t: &TestEngine, pod: IpAddr) -> Client {
    let mut replica = connect_from(t, "orders", OBSERVE_V2, pod, "").await;
    replica
        .register_function_with(json!({
            "type": "registerfunction", "id": "orders::on-event", "private": true,
        }))
        .await;
    registered(&t.engine, "default", "orders::on-event").await;
    replica
}

/// `source` emits `event` through its private source; the replica the
/// engine sends the call to answers with the event, as a source does.
/// The call's `invocationresult`.
async fn emit(source: &mut Client, other: &mut Client, event: Value) -> Value {
    let id = source.call("orders::on-event", event.clone()).await;
    let answered = |f: &Value| f["type"] == "invocationresult";
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if source.has_seen(invoke_of("orders::on-event")) {
                source.serve("orders::on-event", event.clone()).await;
                return;
            }
            if other.has_seen(invoke_of("orders::on-event")) {
                other.serve("orders::on-event", event.clone()).await;
                return;
            }
            if source.has_seen(answered) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the emission reached no replica");
    source.result(id).await
}

/// Another worker observing the private source.
async fn listening(t: &TestEngine) -> Client {
    let mut watcher = connect(t, "watcher", true).await;
    watcher.register_function("watcher::sink").await;
    registered(&t.engine, "default", "watcher::sink").await;
    watcher
        .observe_active(json!({
            "id": "events",
            "source": { "function_id": "orders::on-event" },
            "target": { "function_id": "watcher::sink" },
        }))
        .await;
    watcher
}

/// The event `watcher` gets next.
async fn heard(watcher: &mut Client) -> Value {
    let activation = watcher.invoked("watcher::sink").await;
    watcher.reply(&activation, Value::Null).await;
    activation["data"]["input"].clone()
}

/// Each replica of a worker calls its private source (its events), and the
/// source's observers get them all. Before, only the replica that hosts the
/// function could: the others got FORBIDDEN (the http worker's 500s while
/// its pods rolled).
#[tokio::test]
async fn each_replica_emits_its_private_source() {
    let t = engine().await;
    let mut a = source_in(&t, POD_A).await;
    let mut b = source_in(&t, POD_B).await;
    assert!(eventually(|| replicas(&t, "orders::on-event") == 2).await);
    let mut watcher = listening(&t).await;

    let answer = emit(&mut a, &mut b, json!({ "n": 0 })).await;
    assert!(answer["error"].is_null(), "the host: {answer}");
    assert_eq!(heard(&mut watcher).await, json!({ "n": 0 }));
    let answer = emit(&mut b, &mut a, json!({ "n": 1 })).await;
    assert!(answer["error"].is_null(), "the other replica: {answer}");
    assert_eq!(heard(&mut watcher).await, json!({ "n": 1 }));
    // A connection of another worker still may not.
    let mut other = connect_from(&t, "other", OBSERVE_V2, POD_A, "").await;
    let id = other.call("orders::on-event", json!({})).await;
    assert_eq!(other.result(id).await["error"]["code"], "FORBIDDEN");
}

/// Once the hosting replica is drained, the one that hosts the source in its
/// place emits, and so does the drained one until it leaves; then the one
/// left still does.
#[tokio::test]
async fn a_private_source_is_emitted_across_a_drain_and_a_host_leaving() {
    let t = engine().await;
    let mut a = source_in(&t, POD_A).await;
    let mut b = source_in(&t, POD_B).await;
    assert!(eventually(|| replicas(&t, "orders::on-event") == 2).await);
    let mut watcher = listening(&t).await;
    assert_eq!(
        t.engine.function_owner("default", "orders::on-event"),
        Some(a.worker_id)
    );

    let mut shim = shim_in(&t, POD_A).await;
    drain(&mut shim, json!({ "timeout_ms": 0 })).await;
    assert_eq!(
        t.engine.function_owner("default", "orders::on-event"),
        Some(b.worker_id)
    );
    let answer = emit(&mut b, &mut a, json!({ "n": 0 })).await;
    assert!(answer["error"].is_null(), "the new host: {answer}");
    assert_eq!(heard(&mut watcher).await, json!({ "n": 0 }));
    let answer = emit(&mut a, &mut b, json!({ "n": 1 })).await;
    assert!(answer["error"].is_null(), "the drained replica: {answer}");
    assert_eq!(heard(&mut watcher).await, json!({ "n": 1 }));

    a.disconnect().await;
    assert!(eventually(|| replicas(&t, "orders::on-event") == 1).await);
    let mut none = connect(&t, "none", true).await;
    let answer = emit(&mut b, &mut none, json!({ "n": 2 })).await;
    assert!(answer["error"].is_null(), "after the host left: {answer}");
    assert_eq!(heard(&mut watcher).await, json!({ "n": 2 }));
}

/// The replica that hosts a private source when its host leaves (no drain)
/// emits it.
#[tokio::test]
async fn the_replica_left_when_a_private_sources_host_leaves_emits_it() {
    let t = engine().await;
    let a = source_in(&t, POD_A).await;
    let mut b = source_in(&t, POD_B).await;
    assert!(eventually(|| replicas(&t, "orders::on-event") == 2).await);
    let mut watcher = listening(&t).await;
    a.disconnect().await;
    assert!(
        eventually(|| t.engine.function_owner("default", "orders::on-event") == Some(b.worker_id))
            .await
    );
    let mut none = connect(&t, "none", true).await;
    let answer = emit(&mut b, &mut none, json!({ "n": 0 })).await;
    assert!(answer["error"].is_null(), "{answer}");
    assert_eq!(heard(&mut watcher).await, json!({ "n": 0 }));
}

/// Pod `pod`'s replica of the private source `orders::on-event` with a
/// match hook (`delivery_hooks: true`): an SDK's trigger type, whose
/// observers' table comes from its added hooks.
async fn hooked_source_in(t: &TestEngine, pod: IpAddr) -> Client {
    let mut replica = connect_from(t, "orders", OBSERVE_V2, pod, "").await;
    replica
        .register_function_with(json!({
            "type": "registerfunction", "id": "orders::on-event", "private": true,
            "delivery_hooks": true,
        }))
        .await;
    registered(&t.engine, "default", "orders::on-event").await;
    replica
}

/// `replicas[from]` emits `n` through the hooked source. The replica the
/// engine runs it on answers as an SDK does: its match hook matches the
/// observers it was told of, which only the one hosting them was.
async fn emit_hooked(t: &TestEngine, replicas: &mut [Client], from: usize, n: u64) {
    let host = t.engine.function_owner("default", "orders::on-event");
    let event = json!({ "n": n });
    let id = replicas[from].call("orders::on-event", event.clone()).await;
    let ran = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for (index, replica) in replicas.iter_mut().enumerate() {
                if replica.has_seen(invoke_of("orders::on-event")) {
                    return index;
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the emission reached no replica");
    let replica = &mut replicas[ran];
    let invoke = replica.invoked("orders::on-event").await;
    let matched: &[&str] = if Some(replica.worker_id) == host {
        &["events"]
    } else {
        &[]
    };
    replica.reply_matched(&invoke, event, matched).await;
    let answer = replicas[from].result(id).await;
    assert!(answer["error"].is_null(), "{answer}");
}

/// Emissions `first..first + 4` from `replicas[from]` all reach the
/// observer.
async fn each_emission_heard(
    t: &TestEngine,
    replicas: &mut [Client],
    watcher: &mut Client,
    from: usize,
    first: u64,
) {
    for n in first..first + 4 {
        emit_hooked(t, replicas, from, n).await;
        assert_eq!(
            heard(watcher).await,
            json!({ "n": n }),
            "emission {n} of replica {from}"
        );
    }
}

/// A private source with a match hook: a replica that does not host it
/// emits, and the call runs on the replica hosting its observers, whose
/// hook knows them. Before, the engine did not prefer that replica for a
/// private function, and a call run on another matched no observer.
#[tokio::test]
async fn a_private_source_with_hooks_delivers_what_any_replica_emits() {
    let t = engine().await;
    let mut set = vec![
        hooked_source_in(&t, POD_A).await,
        hooked_source_in(&t, POD_B).await,
    ];
    assert!(eventually(|| replicas(&t, "orders::on-event") == 2).await);
    let mut watcher = listening(&t).await;
    each_emission_heard(&t, &mut set, &mut watcher, 1, 0).await;
    each_emission_heard(&t, &mut set, &mut watcher, 0, 4).await;
}

/// The same once the hosting replica is drained, and once it leaves: the
/// replica hosting the observers in its place runs the calls of the others.
#[tokio::test]
async fn a_private_source_with_hooks_delivers_across_a_drain_and_a_host_leaving() {
    let t = engine().await;
    let mut set = vec![
        hooked_source_in(&t, POD_A).await,
        hooked_source_in(&t, POD_B).await,
        hooked_source_in(&t, POD_C).await,
    ];
    assert!(eventually(|| replicas(&t, "orders::on-event") == 3).await);
    let mut watcher = listening(&t).await;

    let mut shim = shim_in(&t, POD_A).await;
    drain(&mut shim, json!({ "timeout_ms": 0 })).await;
    assert_eq!(
        t.engine.function_owner("default", "orders::on-event"),
        Some(set[1].worker_id)
    );
    each_emission_heard(&t, &mut set, &mut watcher, 2, 0).await;
    each_emission_heard(&t, &mut set, &mut watcher, 0, 4).await;

    let b = set.remove(1);
    b.disconnect().await;
    assert!(
        eventually(
            || t.engine.function_owner("default", "orders::on-event") == Some(set[1].worker_id)
        )
        .await
    );
    each_emission_heard(&t, &mut set, &mut watcher, 0, 8).await;
}

/// What a replica hears once it no longer hosts `function_id`.
fn retired_from(function_id: &'static str) -> impl Fn(&Value) -> bool {
    move |f| hosting(function_id)(f) && f["local_dispatch"] == false && f["observers"] == json!([])
}

/// A drained host hears that it hosts none of the function's observers, so
/// an event source stops there, but only once it answered the calls of it
/// that it holds: its hooks match those still. Before, it heard nothing.
#[tokio::test]
async fn a_drained_host_hears_it_hosts_nothing_once_it_is_idle() {
    let t = engine().await;
    let functions = ["orders::create", "orders::on-event"];
    let mut a = replica_in(&t, POD_A, &functions).await;
    let mut watcher = watched(&t).await;
    let mut caller = connect(&t, "caller", true).await;
    let held = caller.call("orders::create", json!({})).await;
    let call = a.invoked("orders::create").await;
    let mut b = replica_in(&t, POD_B, &functions).await;
    assert!(eventually(|| replicas(&t, "orders::on-event") == 2).await);

    let mut shim = shim_in(&t, POD_A).await;
    let drain_id = shim
        .call("engine::workers::drain", json!({ "timeout_ms": 5000 }))
        .await;
    b.expect("functionregistered", hosting("orders::create"))
        .await;
    // Nothing of this one is in flight.
    a.expect("retired", retired_from("orders::on-event")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !a.has_seen(retired_from("orders::create")),
        "it lost its observers with a call in flight"
    );
    // Its deliver hook calls through the observer. Before, that was refused
    // (`NOT_FUNCTION_OWNER`).
    let active = || {
        t.engine
            .observers
            .get("watch")
            .is_some_and(|o| o.is_active())
    };
    assert!(eventually(active).await);
    let through = json!({ "activation": { "observer_id": "watch" } });
    let delivery = a
        .call_with("watcher::sink", json!({ "n": 1 }), through)
        .await;
    watcher.serve("watcher::sink", json!("delivered")).await;
    assert_eq!(a.result(delivery).await["result"], "delivered");
    a.reply(&call, json!("held")).await;
    assert_eq!(caller.result(held).await["result"], "held");
    let activation = watcher.invoked("watcher::sink").await;
    watcher.reply(&activation, Value::Null).await;
    a.expect("retired", retired_from("orders::create")).await;
    shim.result(drain_id).await;
    assert!(!b.has_seen(retired_from("orders::create")));
}

/// The calls a drained host ran in-process before it heard so are reported
/// to the function's observers. Before, they were dropped
/// (`REPORTER_NOT_OWNER`).
#[tokio::test]
async fn a_drained_hosts_own_calls_still_reach_the_observers() {
    let t = engine().await;
    let mut a = replica_in(&t, POD_A, &["orders::create"]).await;
    let b = replica_in(&t, POD_B, &["orders::create"]).await;
    assert!(eventually(|| replicas(&t, "orders::create") == 2).await);
    let mut watcher = watched(&t).await;
    let mut shim = shim_in(&t, POD_A).await;
    drain(&mut shim, json!({ "timeout_ms": 0 })).await;
    assert_eq!(
        t.engine.function_owner("default", "orders::create"),
        Some(b.worker_id)
    );
    let active = || {
        t.engine
            .observers
            .get("watch")
            .is_some_and(|o| o.is_active())
    };
    assert!(eventually(active).await);

    a.send(json!({
        "type": "invocationsobserved",
        "items": [{
            "function_id": "orders::create",
            "invocation_id": uuid::Uuid::new_v4().to_string(),
            "matched": ["watch"],
            "status": "success",
            "input": { "n": 1 },
            "output": { "ok": true },
            "started_at_ms": 1_760_350_000_000u64,
            "duration_ms": 0.25,
        }],
    }))
    .await;
    let activation = watcher.invoked("watcher::sink").await;
    assert_eq!(activation["data"]["input"], json!({ "n": 1 }));
}

/// A drained replica that made the observer the replicas share, and leaves,
/// owns it no more. Before, it stayed among its owners, and the last replica
/// to unobserve left the observer to it: active, with nobody to stop it.
#[tokio::test]
async fn a_drained_creator_that_leaves_owns_the_shared_observer_no_more() {
    let t = engine().await;
    let _cron = {
        let mut cron = connect(&t, "cron", true).await;
        cron.register_function("cron::on-tick").await;
        registered(&t.engine, "default", "cron::on-tick").await;
        cron
    };
    let tick = |id: &str| {
        json!({
            "id": id,
            "source": { "function_id": "cron::on-tick" },
            "target": { "function_id": "orders::tick" },
        })
    };
    let mut a = replica_in(&t, POD_A, &["orders::tick"]).await;
    a.observe_active(tick("tick-a")).await;
    let mut b = replica_in(&t, POD_B, &["orders::tick"]).await;
    b.observe_active(tick("tick-b")).await;
    let count = || {
        t.engine
            .observers
            .observer_count("default", "cron::on-tick")
    };
    assert_eq!(count(), 1, "the replicas share one observer");

    let mut shim = shim_in(&t, POD_A).await;
    drain(&mut shim, json!({ "timeout_ms": 0 })).await;
    a.disconnect().await;
    assert!(eventually(|| replicas(&t, "orders::tick") == 1).await);
    b.send(json!({ "type": "unobserve", "id": "tick-b" })).await;
    assert!(
        eventually(|| count() == 0).await,
        "the observer stayed with a replica that is gone"
    );
}
