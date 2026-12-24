//! Replicas of a worker (`worker_name_conflict: share`) over real
//! WebSockets: connections with one name share its functions, and each call
//! goes to the replica with the fewest calls in flight.
//!
//! Each test names what the engine did before `share` (on `wait`, or with
//! distinct names) and asserts the opposite.

mod observe_support;

use observe_support::{
    Client, OBSERVE_V2, Setup, TestEngine, connect, connect_with, eventually, registered, spawn,
};
use serde_json::{Value, json};
use std::time::Duration;
use std::time::Instant;

async fn engine() -> TestEngine {
    spawn(Setup {
        worker_manager: Some(json!({ "worker_name_conflict": "share" })),
        ..Setup::default()
    })
    .await
}

fn replicas(t: &TestEngine, function_id: &str) -> usize {
    t.engine.function_replicas("default", function_id)
}

/// `count` replicas named `name`, each registering `functions` (with
/// `features`), once all of them host every function.
async fn replica_set(
    t: &TestEngine,
    name: &str,
    features: &[&str],
    functions: &[&str],
    count: usize,
) -> Vec<Client> {
    let mut set = Vec::new();
    for n in 1..=count {
        let mut replica = connect_with(t, name, features).await;
        for function in functions {
            replica.register_function(function).await;
        }
        for function in functions {
            registered(&t.engine, "default", function).await;
            assert!(
                eventually(|| replicas(t, function) == n).await,
                "{function}: replica {n} never joined"
            );
        }
        set.push(replica);
    }
    set
}

fn invoke_of(function_id: &'static str) -> impl Fn(&Value) -> bool {
    move |f| f["type"] == "invokefunction" && f["function_id"] == function_id
}

/// The calls of `function_id` `replica` received so far.
async fn take_calls(replica: &mut Client, function_id: &'static str) -> Vec<Value> {
    let mut calls = Vec::new();
    while replica.has_seen(invoke_of(function_id)) {
        calls.push(replica.invoked(function_id).await);
    }
    calls
}

/// Waits until the replicas received `total` calls of `function_id` between
/// them; returns each one's.
async fn calls_to(set: &mut [Client], function_id: &'static str, total: usize) -> Vec<Vec<Value>> {
    let mut calls = vec![Vec::new(); set.len()];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        for (replica, got) in set.iter_mut().zip(calls.iter_mut()) {
            got.extend(take_calls(replica, function_id).await);
        }
        let received: usize = calls.iter().map(Vec::len).sum();
        if received >= total {
            assert_eq!(received, total, "more calls than were made");
            return calls;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{received}/{total} calls of {function_id} reached the replicas"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Before: on `wait`, the second connection named `api` waited for the name
/// and got 0 of 20 calls. Now each replica takes a call while the others
/// hold theirs: the fewest in flight first.
#[tokio::test]
async fn share_spreads_calls_by_the_fewest_in_flight() {
    let t = engine().await;
    let mut set = replica_set(&t, "api", &[], &["api::work"], 3).await;
    for client in &set {
        assert_eq!(
            t.engine
                .worker_registry
                .get_worker_name(&client.worker_id)
                .as_deref(),
            Some("api")
        );
    }
    let mut caller = connect(&t, "caller", true).await;

    for round in 0..2 {
        let mut calls = Vec::new();
        for i in 0..3 {
            calls.push(
                caller
                    .call("api::work", json!({ "round": round, "i": i }))
                    .await,
            );
        }
        // Nobody answers yet: each call finds the others busy.
        let received = calls_to(&mut set, "api::work", 3).await;
        for (n, got) in received.iter().enumerate() {
            assert_eq!(got.len(), 1, "round {round}: replica {n} got {}", got.len());
        }
        for (replica, got) in set.iter_mut().zip(&received) {
            replica.reply(&got[0], json!("done")).await;
        }
        for id in calls {
            assert_eq!(caller.result(id).await["result"], "done");
        }
    }
}

/// A call queued for a replica stays with it: its replica closing fails the
/// call (`invocation_stopped`), and no other replica ever sees it.
#[tokio::test]
async fn a_queued_call_is_never_resent() {
    let t = engine().await;
    let mut set = replica_set(&t, "api", &[], &["api::work"], 2).await;
    let mut caller = connect(&t, "caller", true).await;

    let id = caller.call("api::work", json!({})).await;
    let received = calls_to(&mut set, "api::work", 1).await;
    let (holder, other) = if received[0].is_empty() {
        (1, 0)
    } else {
        (0, 1)
    };
    let invocation = received[holder][0]["invocation_id"].clone();

    let mut remaining = set.remove(other);
    set.remove(0).disconnect().await;
    let result = caller.result(id).await;
    assert_eq!(result["error"]["code"], "invocation_stopped", "{result}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !remaining.has_seen(|f| f["type"] == "invokefunction" && f["invocation_id"] == invocation),
        "the call was sent again"
    );
}

/// A replica registering the function with another description is refused
/// that function, and gets none of its calls.
#[tokio::test]
async fn a_replica_with_another_descriptor_is_refused() {
    let t = engine().await;
    let mut set = replica_set(&t, "api", &[], &["api::work"], 1).await;
    let mut odd = connect_with(&t, "api", &[]).await;
    odd.register_function_with(json!({
        "type": "registerfunction",
        "id": "api::work",
        "description": "another version",
    }))
    .await;
    let refused = odd
        .expect("registrationrejected", |f| {
            f["type"] == "registrationrejected" && f["function_id"] == "api::work"
        })
        .await;
    assert_eq!(refused["code"], "FUNCTION_NAMESPACE_CONFLICT");
    assert_eq!(replicas(&t, "api::work"), 1);

    let mut caller = connect(&t, "caller", true).await;
    for _ in 0..3 {
        let id = caller.call("api::work", json!({})).await;
        set[0].serve("api::work", json!(1)).await;
        caller.result(id).await;
    }
    assert!(!odd.has_seen(invoke_of("api::work")));
}

/// Before: a rolling deploy that changes a function's description left the
/// function with no host once the old replicas left, since the new ones
/// were refused it and never asked again. Now the refused replicas host it
/// as the last old one leaves, on the connections they have.
#[tokio::test]
async fn a_refused_replica_hosts_the_function_when_the_last_old_one_leaves() {
    let t = engine().await;
    let mut old = replica_set(&t, "api", &[], &["api::work"], 2).await;
    let mut new = Vec::new();
    for _ in 0..2 {
        let mut replica = connect_with(&t, "api", &[]).await;
        replica
            .register_function_with(json!({
                "type": "registerfunction",
                "id": "api::work",
                "description": "v2",
            }))
            .await;
        replica
            .expect("registrationrejected", |f| {
                f["type"] == "registrationrejected" && f["function_id"] == "api::work"
            })
            .await;
        new.push(replica);
    }
    assert_eq!(replicas(&t, "api::work"), 2);

    old.remove(0).disconnect().await;
    assert!(eventually(|| replicas(&t, "api::work") == 1).await);
    old.remove(0).disconnect().await;
    assert!(
        eventually(|| replicas(&t, "api::work") == 2).await,
        "the refused replicas never got the function: {} host it",
        replicas(&t, "api::work")
    );
    let mut caller = connect(&t, "caller", true).await;
    for n in 0..4 {
        let id = caller.call("api::work", json!({ "n": n })).await;
        let received = calls_to(&mut new, "api::work", 1).await;
        let serving = received.iter().position(|got| !got.is_empty()).unwrap();
        new[serving].reply(&received[serving][0], json!(n)).await;
        assert_eq!(caller.result(id).await["result"], n);
    }
}

/// Another worker with the function stays a conflict, as before: sharing is
/// for connections of one name.
#[tokio::test]
async fn another_worker_cannot_join() {
    let t = engine().await;
    let _set = replica_set(&t, "api", &[], &["api::work"], 2).await;
    let mut other = connect(&t, "billing", true).await;
    other.register_function("api::work").await;
    other
        .expect("registrationrejected", |f| {
            f["type"] == "registrationrejected" && f["function_id"] == "api::work"
        })
        .await;
    assert_eq!(replicas(&t, "api::work"), 2);
}

/// A replica leaving takes only itself out: the function stays, and the
/// others keep serving it. The last one leaving removes it.
#[tokio::test]
async fn a_replica_leaving_removes_only_itself() {
    let t = engine().await;
    let mut set = replica_set(&t, "api", &[], &["api::work"], 3).await;
    let mut caller = connect(&t, "caller", true).await;

    set.remove(0).disconnect().await;
    assert!(eventually(|| replicas(&t, "api::work") == 2).await);
    assert!(t.engine.functions.get("default", "api::work").is_some());
    for _ in 0..4 {
        let id = caller.call("api::work", json!({})).await;
        let received = calls_to(&mut set, "api::work", 1).await;
        let serving = received.iter().position(|got| !got.is_empty()).unwrap();
        set[serving].reply(&received[serving][0], json!("ok")).await;
        assert_eq!(caller.result(id).await["result"], "ok");
    }

    set.remove(0).disconnect().await;
    assert!(eventually(|| replicas(&t, "api::work") == 1).await);
    set.remove(0).disconnect().await;
    assert!(eventually(|| t.engine.functions.get("default", "api::work").is_none()).await);
}

/// Before: one worker's `unregisterfunction` left nobody to call. Now it is
/// one replica draining: new calls go to the others, and the call it holds
/// still completes.
#[tokio::test]
async fn unregister_drains_one_replica() {
    let t = engine().await;
    let mut set = replica_set(&t, "api", &[], &["api::slow"], 2).await;
    let mut caller = connect(&t, "caller", true).await;

    let held = caller.call("api::slow", json!({ "n": 1 })).await;
    let received = calls_to(&mut set, "api::slow", 1).await;
    let draining = received.iter().position(|got| !got.is_empty()).unwrap();
    let invoke = received[draining][0].clone();
    set[draining]
        .send(json!({ "type": "unregisterfunction", "id": "api::slow" }))
        .await;
    assert!(eventually(|| replicas(&t, "api::slow") == 1).await);

    for n in 2..5 {
        let id = caller.call("api::slow", json!({ "n": n })).await;
        let received = calls_to(&mut set, "api::slow", 1).await;
        assert!(
            received[draining].is_empty(),
            "a new call reached the draining replica"
        );
        set[1 - draining]
            .reply(&received[1 - draining][0], json!(n))
            .await;
        assert_eq!(caller.result(id).await["result"], n);
    }

    set[draining].reply(&invoke, json!("held")).await;
    assert_eq!(caller.result(held).await["result"], "held");
}

fn observer(id: &str, source: Value, target: &str) -> Value {
    json!({ "id": id, "source": source, "target": { "function_id": target } })
}

/// The observers of a replicated function see every call, whichever replica
/// answered it. Replicas that do not say how their calls are delivered
/// (no `observe.v2`) take turns.
#[tokio::test]
async fn an_observer_of_a_replicated_function_sees_every_replica_s_calls() {
    let t = engine().await;
    let mut set = replica_set(&t, "orders", &[], &["orders::create"], 2).await;
    let mut alerts = connect(&t, "alerts", true).await;
    alerts.register_function("alerts::big-order").await;
    registered(&t.engine, "default", "alerts::big-order").await;
    alerts
        .observe_active(observer(
            "obs-orders",
            json!({ "function_id": "orders::create" }),
            "alerts::big-order",
        ))
        .await;
    let mut caller = connect(&t, "caller", true).await;

    let mut served = [0, 0];
    for n in 0..4 {
        let id = caller.call("orders::create", json!({ "n": n })).await;
        let received = calls_to(&mut set, "orders::create", 1).await;
        let serving = received.iter().position(|got| !got.is_empty()).unwrap();
        served[serving] += 1;
        set[serving]
            .reply(&received[serving][0], json!({ "n": n }))
            .await;
        caller.result(id).await;
        alerts.serve("alerts::big-order", Value::Null).await;
    }
    assert_eq!(served, [2, 2], "the replicas take turns");
}

/// With `observe.v2`, a replica's answer says which observers a call is
/// delivered to, and only the replica that hosts the observers knows them:
/// the calls of an observed function with a match hook (its answers carry
/// `matched`) go to it.
#[tokio::test]
async fn an_observed_function_s_calls_go_to_the_replica_that_hosts_its_observers() {
    let t = engine().await;
    let mut set = replica_set(&t, "orders", OBSERVE_V2, &["orders::create"], 2).await;
    let mut alerts = connect(&t, "alerts", true).await;
    alerts.register_function("alerts::big-order").await;
    registered(&t.engine, "default", "alerts::big-order").await;
    alerts
        .observe_active(observer(
            "obs-orders",
            json!({ "function_id": "orders::create" }),
            "alerts::big-order",
        ))
        .await;
    let mut caller = connect(&t, "caller", true).await;

    for n in 0..4 {
        let id = caller.call("orders::create", json!({ "n": n })).await;
        let received = calls_to(&mut set, "orders::create", 1).await;
        assert_eq!(
            received[0].len(),
            1,
            "call {n} went to the replica without observers"
        );
        set[0]
            .reply_matched(&received[0][0], json!({ "n": n }), &["obs-orders"])
            .await;
        caller.result(id).await;
        alerts.serve("alerts::big-order", Value::Null).await;
    }
}

/// A replica named `name` (`observe.v2`) registering `function_id`, saying
/// `hooks` of its match and deliver hooks (`None`: nothing, as an SDK that
/// does not say).
async fn declaring_replica(
    t: &TestEngine,
    name: &str,
    function_id: &str,
    hooks: Option<bool>,
) -> Client {
    let mut replica = connect_with(t, name, OBSERVE_V2).await;
    replica
        .register_function_with(registration(function_id, hooks))
        .await;
    replica
}

fn registration(function_id: &str, hooks: Option<bool>) -> Value {
    let mut frame = json!({ "type": "registerfunction", "id": function_id });
    if let Some(hooks) = hooks {
        frame["delivery_hooks"] = json!(hooks);
    }
    frame
}

/// Replicas of `orders` hosting `orders::create`, the n-th saying
/// `hooks[n]`, once all of them host it.
async fn declaring_set(t: &TestEngine, hooks: &[Option<bool>]) -> Vec<Client> {
    let mut set = Vec::new();
    for (n, hooks) in hooks.iter().enumerate() {
        set.push(declaring_replica(t, "orders", "orders::create", *hooks).await);
        assert!(
            eventually(|| replicas(t, "orders::create") == n + 1).await,
            "replica {n} never joined"
        );
    }
    set
}

/// `calls` calls of `function_id`, which `listener` observes for `target`,
/// each answered as its replica's code would: `hooked[n]` with a match hook
/// that matched none (`matched: []`), the others with neither `matched` nor
/// `delivered`. `listener` serves the activation of each one answered
/// without a hook. How many each replica got.
async fn observed_calls(
    set: &mut [Client],
    caller: &mut Client,
    listener: &mut Client,
    target: &str,
    function_id: &'static str,
    hooked: &[bool],
    calls: usize,
) -> Vec<usize> {
    let mut got = vec![0; set.len()];
    for n in 0..calls {
        let id = caller.call(function_id, json!({ "n": n })).await;
        let received = calls_to(set, function_id, 1).await;
        let r = received.iter().position(|got| !got.is_empty()).unwrap();
        got[r] += 1;
        if hooked[r] {
            set[r]
                .reply_matched(&received[r][0], json!({ "n": n }), &[])
                .await;
        } else {
            set[r].reply(&received[r][0], json!({ "n": n })).await;
        }
        caller.result(id).await;
        if !hooked[r] {
            listener.serve(target, Value::Null).await;
        }
    }
    got
}

/// `listener`, which hosts `target`, observes `function_id` with it.
async fn observed_by(t: &TestEngine, name: &str, function_id: &str, target: &str) -> Client {
    let mut listener = connect(t, name, true).await;
    listener.register_function(target).await;
    registered(&t.engine, "default", target).await;
    listener
        .observe_active(observer(
            &format!("obs-{name}"),
            json!({ "function_id": function_id }),
            target,
        ))
        .await;
    listener
}

const CREATE: &str = "orders::create";
const RECORD: &str = "audit::record";

/// Before: once the replica hosting the observers answered with neither
/// `matched` nor `delivered`, an observed call went to any replica, and one
/// whose code has a match hook (a rolling deploy that adds one) answered
/// `matched: []`: the observers never got the call, again and again. Now
/// a replica that registered the function saying it has a hook gets no
/// observed call, and neither does one that said nothing (an older SDK).
#[tokio::test]
async fn an_observed_call_skips_a_replica_with_a_match_hook_or_that_says_nothing() {
    for newer in [Some(true), None] {
        let t = engine().await;
        let mut set = declaring_set(&t, &[Some(false), newer]).await;
        let mut caller = connect(&t, "caller", true).await;
        let mut audit = observed_by(&t, "audit", CREATE, RECORD).await;
        let got = observed_calls(
            &mut set,
            &mut caller,
            &mut audit,
            RECORD,
            CREATE,
            &[false, true],
            8,
        )
        .await;
        assert_eq!(got, vec![8, 0], "{newer:?}: observed calls reached it");
    }
}

/// Before: a replica got observed calls only after it had answered one
/// unobserved, so one that joined while an observer existed (the HPA
/// scaling out) never got any: every observed call stayed with the first
/// pod. Now a replica that says it has no hook gets them from the start.
#[tokio::test]
async fn an_observer_made_before_the_second_replica_spreads_its_calls() {
    let t = engine().await;
    let mut set = declaring_set(&t, &[Some(false)]).await;
    let mut caller = connect(&t, "caller", true).await;
    let mut audit = observed_by(&t, "audit", CREATE, RECORD).await;
    set.push(declaring_replica(&t, "orders", CREATE, Some(false)).await);
    assert!(eventually(|| replicas(&t, CREATE) == 2).await);

    let got = observed_calls(
        &mut set,
        &mut caller,
        &mut audit,
        RECORD,
        CREATE,
        &[false, false],
        8,
    )
    .await;
    assert!(
        got[0] >= 2 && got[1] >= 2,
        "observed calls did not spread: {got:?}"
    );
}

/// Before: a rolling deploy of replicas without hooks ended with every
/// observed call on one replica, since the new ones never answered an
/// unobserved call. Now the calls spread over the new replicas as the old
/// ones leave, and no activation is lost.
#[tokio::test]
async fn a_rolling_deploy_of_replicas_without_hooks_keeps_observed_calls_spread() {
    let t = engine().await;
    let mut set = declaring_set(&t, &[Some(false), Some(false)]).await;
    let mut caller = connect(&t, "caller", true).await;
    let mut audit = observed_by(&t, "audit", CREATE, RECORD).await;
    observed_calls(
        &mut set,
        &mut caller,
        &mut audit,
        RECORD,
        CREATE,
        &[false, false],
        4,
    )
    .await;

    for _ in 0..2 {
        set.push(declaring_replica(&t, "orders", CREATE, Some(false)).await);
        assert!(eventually(|| replicas(&t, CREATE) == 3).await);
        observed_calls(
            &mut set,
            &mut caller,
            &mut audit,
            RECORD,
            CREATE,
            &[false; 3],
            6,
        )
        .await;
        set.remove(0).disconnect().await;
        assert!(eventually(|| replicas(&t, CREATE) == 2).await);
        assert!(
            eventually(|| t.engine.observers.get("obs-audit").map(|o| o.state())
                == Some(iii::protocol::ObserverState::Active))
            .await
        );
    }
    let got = observed_calls(
        &mut set,
        &mut caller,
        &mut audit,
        RECORD,
        CREATE,
        &[false, false],
        8,
    )
    .await;
    assert!(
        got[0] >= 2 && got[1] >= 2,
        "observed calls did not spread: {got:?}"
    );
}

/// A replica that sets a match hook after it registered the function says
/// so again (`registerfunction` with `delivery_hooks: true`): from then on
/// it gets no observed call. Before, only its answers told, after a lost
/// activation.
#[tokio::test]
async fn an_observed_call_stops_going_to_a_replica_once_it_declares_a_hook() {
    let t = engine().await;
    let mut set = declaring_set(&t, &[Some(false), Some(false)]).await;
    let mut caller = connect(&t, "caller", true).await;
    let mut audit = observed_by(&t, "audit", CREATE, RECORD).await;
    let got = observed_calls(
        &mut set,
        &mut caller,
        &mut audit,
        RECORD,
        CREATE,
        &[false, false],
        8,
    )
    .await;
    assert!(got[1] >= 2, "the calls stayed with one replica: {got:?}");

    set[1].send(registration(CREATE, Some(true))).await;
    assert!(
        eventually(|| t.engine.function_replicas("default", CREATE) == 2
            && !t
                .engine
                .declares_no_delivery_hooks(set[1].worker_id, CREATE))
        .await
    );
    let got = observed_calls(
        &mut set,
        &mut caller,
        &mut audit,
        RECORD,
        CREATE,
        &[false, true],
        8,
    )
    .await;
    assert_eq!(
        got,
        vec![8, 0],
        "observed calls reached the replica with a hook"
    );
}

/// When the replica hosting the observers leaves, the next one hosts them;
/// a replica that joins afterwards saying it has a hook gets no observed
/// call.
#[tokio::test]
async fn a_replica_joining_after_the_host_left_gets_observed_calls_by_what_it_says() {
    let t = engine().await;
    let mut set = declaring_set(&t, &[Some(false), Some(false)]).await;
    let mut caller = connect(&t, "caller", true).await;
    let mut audit = observed_by(&t, "audit", CREATE, RECORD).await;
    observed_calls(
        &mut set,
        &mut caller,
        &mut audit,
        RECORD,
        CREATE,
        &[false, false],
        4,
    )
    .await;

    set.remove(0).disconnect().await;
    assert!(eventually(|| replicas(&t, CREATE) == 1).await);
    assert!(
        eventually(|| t.engine.observers.get("obs-audit").map(|o| o.state())
            == Some(iii::protocol::ObserverState::Active))
        .await
    );
    set.push(declaring_replica(&t, "orders", CREATE, Some(true)).await);
    assert!(eventually(|| replicas(&t, CREATE) == 2).await);
    let got = observed_calls(
        &mut set,
        &mut caller,
        &mut audit,
        RECORD,
        CREATE,
        &[false, true],
        8,
    )
    .await;
    assert_eq!(
        got,
        vec![8, 0],
        "observed calls reached the replica with a hook"
    );
}

/// Before: an observer of a function without match or deliver hooks (an
/// `iii observe`, the console's live tail) sent every call of the function
/// to the replica hosting the observers. Now calls spread among the
/// replicas that said they have neither hook, and the observer still sees
/// each one.
#[tokio::test]
async fn an_observer_of_a_function_without_hooks_keeps_its_calls_spread() {
    let t = engine().await;
    let mut set = declaring_set(&t, &[Some(false), Some(false)]).await;
    let mut caller = connect(&t, "caller", true).await;
    let mut tail = connect(&t, "tail", true).await;
    tail.register_function("tail::print").await;
    registered(&t.engine, "default", "tail::print").await;
    tail.observe_active(observer(
        "obs-tail",
        json!({ "function_id": "orders::create" }),
        "tail::print",
    ))
    .await;

    let mut served = [0, 0];
    for n in 0..6 {
        let id = caller.call("orders::create", json!({ "n": n })).await;
        let received = calls_to(&mut set, "orders::create", 1).await;
        let serving = received.iter().position(|got| !got.is_empty()).unwrap();
        served[serving] += 1;
        set[serving]
            .reply(&received[serving][0], json!({ "n": n }))
            .await;
        caller.result(id).await;
        tail.serve("tail::print", Value::Null).await;
    }
    assert!(
        served[1] >= 2,
        "the calls stayed with one replica: {served:?}"
    );
}

/// Before: a replica that unregistered a function (draining) answered the
/// calls it held, and the engine refused those answers for the function's
/// observers (`REPORTER_NOT_OWNER`): their events were lost. Now an answer
/// counts where the engine sent the call.
#[tokio::test]
async fn a_draining_replica_s_answers_still_reach_the_observers() {
    let t = engine().await;
    let mut set = replica_set(&t, "orders", OBSERVE_V2, &["orders::create"], 2).await;
    let mut audit = connect(&t, "audit", true).await;
    audit.register_function("audit::record").await;
    registered(&t.engine, "default", "audit::record").await;
    audit
        .observe_active(observer(
            "obs-audit",
            json!({ "function_id": "orders::create" }),
            "audit::record",
        ))
        .await;
    let mut caller = connect(&t, "caller", true).await;

    let id = caller.call("orders::create", json!({ "n": 1 })).await;
    let held = set[0].invoked("orders::create").await;
    set[0]
        .send(json!({ "type": "unregisterfunction", "id": "orders::create" }))
        .await;
    assert!(eventually(|| replicas(&t, "orders::create") == 1).await);
    set[0].reply(&held, json!({ "n": 1 })).await;
    assert_eq!(caller.result(id).await["result"]["n"], 1);
    let activation = audit.invoked("audit::record").await;
    assert_eq!(activation["activation"]["observer_id"], "obs-audit");
}

/// An observer each replica made of an engine-hosted source reaches its own
/// replica: every replica hears about the change.
#[tokio::test]
async fn an_observer_of_an_engine_source_reaches_the_replica_that_made_it() {
    let t = engine().await;
    let mut set = replica_set(&t, "api", OBSERVE_V2, &["api::functions-changed"], 3).await;
    for (n, replica) in set.iter_mut().enumerate() {
        replica
            .observe_active(observer(
                &format!("changes-{n}"),
                json!({ "function_id": "engine::on-functions-changed" }),
                "api::functions-changed",
            ))
            .await;
    }
    let _orders = connect(&t, "orders", true).await;
    let mut late = connect(&t, "late", true).await;
    late.register_function("late::new").await;
    registered(&t.engine, "default", "late::new").await;

    for (n, replica) in set.iter_mut().enumerate() {
        let activation = replica.invoked("api::functions-changed").await;
        assert_eq!(
            activation["activation"]["observer_id"],
            format!("changes-{n}"),
            "replica {n} got another replica's activation"
        );
        replica.reply(&activation, Value::Null).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    for (n, replica) in set.iter_mut().enumerate() {
        for activation in take_calls(replica, "api::functions-changed").await {
            assert_eq!(
                activation["activation"]["observer_id"],
                format!("changes-{n}")
            );
        }
    }
}

/// On a listener that does not share names (the default), a function its
/// worker registers again is published again, as before `share` existed.
#[tokio::test]
async fn without_share_a_function_registered_again_is_published_again() {
    let t = spawn(Setup::default()).await;
    let mut watch = connect(&t, "watch", true).await;
    watch.register_function("watch::changed").await;
    registered(&t.engine, "default", "watch::changed").await;
    watch
        .observe_active(observer(
            "changes",
            json!({ "function_id": "engine::on-functions-changed" }),
            "watch::changed",
        ))
        .await;
    let mut orders = connect(&t, "orders", true).await;
    orders.register_function("orders::create").await;
    registered(&t.engine, "default", "orders::create").await;
    let first = watch.invoked("watch::changed").await;
    watch.reply(&first, Value::Null).await;
    // Whatever else the first registration published.
    tokio::time::sleep(Duration::from_millis(300)).await;
    take_calls(&mut watch, "watch::changed").await;

    orders.register_function("orders::create").await;
    watch.invoked("watch::changed").await;
}

/// The first replica hosts the function's observers; when it leaves, the
/// next one gets `functionregistered` with them, and they keep firing.
#[tokio::test]
async fn the_next_replica_hosts_the_observers_when_the_first_leaves() {
    let t = engine().await;
    let mut set = replica_set(&t, "orders", OBSERVE_V2, &["orders::create"], 2).await;
    let mut audit = connect(&t, "audit", true).await;
    audit.register_function("audit::record").await;
    registered(&t.engine, "default", "audit::record").await;
    audit
        .observe_active(observer(
            "obs-audit",
            json!({ "function_id": "orders::create" }),
            "audit::record",
        ))
        .await;
    assert!(set[0].has_seen(|f| f["type"] == "observeradded"));
    assert!(!set[1].has_seen(|f| f["type"] == "observeradded"));

    set.remove(0).disconnect().await;
    let announced = set[0]
        .expect("functionregistered", |f| {
            f["type"] == "functionregistered" && f["id"] == "orders::create"
        })
        .await;
    assert_eq!(announced["observers"][0]["id"], "obs-audit", "{announced}");
    assert!(
        eventually(|| t.engine.observers.get("obs-audit").map(|o| o.state())
            == Some(iii::protocol::ObserverState::Active))
        .await
    );

    let mut caller = connect(&t, "caller", true).await;
    let id = caller.call("orders::create", json!({})).await;
    set[0].serve("orders::create", json!({ "ok": true })).await;
    caller.result(id).await;
    audit.serve("audit::record", Value::Null).await;
}

// ── One observer for all the replicas ───────────────────────────────────

/// A provider hosting `function_id`, which takes args (as `http::on-request`
/// or `cron::on-tick` do).
async fn provider(t: &TestEngine, name: &str, function_id: &str) -> Client {
    let mut client = connect(t, name, true).await;
    client
        .register_function_with(json!({
            "type": "registerfunction",
            "id": function_id,
            "args_format": { "type": "object" },
        }))
        .await;
    registered(&t.engine, "default", function_id).await;
    client
}

fn observer_of(id: &str, source: &str, args: Value, target: &str) -> Value {
    observer(id, json!({ "function_id": source, "args": args }), target)
}

fn added(id: &'static str) -> impl Fn(&Value) -> bool {
    move |f| f["type"] == "observeradded" && f["observer"]["id"] == id
}

fn removed(id: &'static str) -> impl Fn(&Value) -> bool {
    move |f| f["type"] == "observerremoved" && f["id"] == id
}

/// `set[n]` observes `source` with `args` under `ids[n]`, for `target`.
async fn observe_each(set: &mut [Client], ids: &[&str], source: &str, args: &Value, target: &str) {
    for (replica, id) in set.iter_mut().zip(ids) {
        replica
            .observe_active(observer_of(id, source, args.clone(), target))
            .await;
    }
}

/// Before: three copies (distinct names) observing one tick made three
/// observers, and one tick ran the target three times. Now the replicas'
/// observers are one: the provider hears of one, and a tick runs once.
#[tokio::test]
async fn replicas_observing_one_tick_run_it_once() {
    let t = engine().await;
    let mut cron = provider(&t, "cron", "cron::on-tick").await;
    let mut set = replica_set(&t, "jobs", &[], &["jobs::tick"], 3).await;
    let tick = json!({ "expression": "0 * * * * * *" });
    observe_each(
        &mut set,
        &["tick-0", "tick-1", "tick-2"],
        "cron::on-tick",
        &tick,
        "jobs::tick",
    )
    .await;
    cron.expect("observeradded", added("tick-0")).await;

    let id = cron.call("cron::on-tick", json!({ "at": 1 })).await;
    cron.serve("cron::on-tick", json!({ "at": 1 })).await;
    cron.result(id).await;
    let runs = calls_to(&mut set, "jobs::tick", 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let late: usize = {
        let mut late = 0;
        for replica in set.iter_mut() {
            late += take_calls(replica, "jobs::tick").await.len();
        }
        late
    };
    assert_eq!(late, 0, "one tick ran the target more than once");
    assert_eq!(runs.iter().map(Vec::len).sum::<usize>(), 1);
    assert!(!cron.has_seen(added("tick-1")) && !cron.has_seen(added("tick-2")));
}

/// Before (iii-hq/iii#2084, on `wait`): the provider was told to drop the old
/// pod's route before the new pod's reached it. Now the new pod shares the
/// route, and the old one leaving changes nothing at the provider.
#[tokio::test]
async fn a_pod_swap_keeps_the_route() {
    let t = engine().await;
    let mut http = provider(&t, "http", "http::on-request").await;
    let route = json!({ "method": "GET", "path": "/hello" });
    let mut set = replica_set(&t, "api", &[], &["api::hello"], 2).await;
    observe_each(
        &mut set,
        &["route-a", "route-b"],
        "http::on-request",
        &route,
        "api::hello",
    )
    .await;
    http.expect("observeradded", added("route-a")).await;

    let left = Instant::now();
    set.remove(0).disconnect().await;
    assert!(eventually(|| replicas(&t, "api::hello") == 1).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !http.has_seen(removed("route-a")),
        "the route left the provider"
    );
    assert!(
        !http.has_seen(added("route-b")),
        "the provider got a second route"
    );
    assert_eq!(
        t.engine.observers.get("route-a").map(|o| o.state()),
        Some(iii::protocol::ObserverState::Active)
    );

    let id = http
        .call("http::on-request", json!({ "path": "/hello" }))
        .await;
    http.serve("http::on-request", json!({ "status": 200 }))
        .await;
    http.result(id).await;
    set[0].serve("api::hello", json!("hello")).await;
    eprintln!(
        "MEASURED pod swap with share: the route stayed; served {:?} after the old pod closed",
        left.elapsed()
    );
}

/// `max_in_flight` is per replica: two replicas sharing an observer with
/// `max_in_flight: 1` run two activations at once, and a third waits.
#[tokio::test]
async fn each_replica_brings_its_own_max_in_flight() {
    let t = engine().await;
    let mut cron = provider(&t, "cron", "cron::on-tick").await;
    let mut set = replica_set(&t, "jobs", &[], &["jobs::tick"], 2).await;
    let tick = json!({ "expression": "* * * * * * *" });
    for (replica, id) in set.iter_mut().zip(["tick-a", "tick-b"]) {
        let mut frame = observer_of(id, "cron::on-tick", tick.clone(), "jobs::tick");
        frame["max_in_flight"] = json!(1);
        replica.observe_active(frame).await;
    }
    cron.expect("observeradded", added("tick-a")).await;

    for at in 0..3 {
        let id = cron.call("cron::on-tick", json!({ "at": at })).await;
        cron.serve("cron::on-tick", json!({ "at": at })).await;
        cron.result(id).await;
    }
    let running = calls_to(&mut set, "jobs::tick", 2).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut early = 0;
    for replica in set.iter_mut() {
        early += take_calls(replica, "jobs::tick").await.len();
    }
    assert_eq!(early, 0, "a third activation ran past max_in_flight");
    let busy = running.iter().position(|got| !got.is_empty()).unwrap();
    set[busy].reply(&running[busy][0], Value::Null).await;
    let third = calls_to(&mut set, "jobs::tick", 1).await;
    assert_eq!(third.iter().map(Vec::len).sum::<usize>(), 1);
}

/// A replica unobserving stops owning the observer; the last one disposes
/// of it.
#[tokio::test]
async fn the_last_replica_to_unobserve_removes_the_observer() {
    let t = engine().await;
    let mut cron = provider(&t, "cron", "cron::on-tick").await;
    let mut set = replica_set(&t, "jobs", &[], &["jobs::tick"], 2).await;
    let tick = json!({ "expression": "0 * * * * * *" });
    observe_each(
        &mut set,
        &["tick-a", "tick-b"],
        "cron::on-tick",
        &tick,
        "jobs::tick",
    )
    .await;
    cron.expect("observeradded", added("tick-a")).await;

    set[0]
        .send(json!({ "type": "unobserve", "id": "tick-a" }))
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !cron.has_seen(removed("tick-a")),
        "one replica's unobserve removed it"
    );

    set[1]
        .send(json!({ "type": "unobserve", "id": "tick-b" }))
        .await;
    cron.expect("observerremoved", removed("tick-a")).await;
    assert!(eventually(|| t.engine.observers.get("tick-a").is_none()).await);
}

/// Each replica hears the shared observer's state under the id it gave it.
#[tokio::test]
async fn each_replica_hears_the_shared_observer_under_its_own_id() {
    let t = engine().await;
    let cron = provider(&t, "cron", "cron::on-tick").await;
    let mut set = replica_set(&t, "jobs", &[], &["jobs::tick"], 2).await;
    let tick = json!({ "expression": "0 * * * * * *" });
    observe_each(
        &mut set,
        &["tick-a", "tick-b"],
        "cron::on-tick",
        &tick,
        "jobs::tick",
    )
    .await;

    cron.disconnect().await;
    set[0].state_becomes("tick-a", "pending").await;
    set[1].state_becomes("tick-b", "pending").await;
}

/// Observers with another spec stay apart, one each.
#[tokio::test]
async fn replicas_observing_with_other_args_keep_their_own_observers() {
    let t = engine().await;
    let mut cron = provider(&t, "cron", "cron::on-tick").await;
    let mut set = replica_set(&t, "jobs", &[], &["jobs::tick"], 2).await;
    set[0]
        .observe_active(observer_of(
            "every-minute",
            "cron::on-tick",
            json!({ "expression": "0 * * * * * *" }),
            "jobs::tick",
        ))
        .await;
    set[1]
        .observe_active(observer_of(
            "every-hour",
            "cron::on-tick",
            json!({ "expression": "0 0 * * * * *" }),
            "jobs::tick",
        ))
        .await;
    cron.expect("observeradded", added("every-minute")).await;
    cron.expect("observeradded", added("every-hour")).await;
}

/// Before: a new observer under an id a shared observer had used inherited
/// that observer's owners, without its own creator: when the creator left,
/// the observer was suspended with another replica still owning it, and its
/// route or schedule was withdrawn. Now the new observer owns its shares
/// from scratch.
#[tokio::test]
async fn an_observer_reusing_an_id_does_not_inherit_its_owners() {
    let t = engine().await;
    let mut cron = provider(&t, "cron", "cron::on-tick").await;
    let tick = json!({ "expression": "0 * * * * * *" });
    let mut old = replica_set(&t, "jobs", &[], &["jobs::tick"], 2).await;
    observe_each(
        &mut old,
        &["tick", "tick"],
        "cron::on-tick",
        &tick,
        "jobs::tick",
    )
    .await;
    cron.expect("added", added("tick")).await;
    for replica in old {
        replica.disconnect().await;
    }
    cron.expect("removed while away", removed("tick")).await;
    assert!(eventually(|| replicas(&t, "jobs::tick") == 0).await);

    let mut new = replica_set(&t, "jobs", &[], &["jobs::tick"], 2).await;
    observe_each(
        &mut new,
        &["tick", "tick"],
        "cron::on-tick",
        &tick,
        "jobs::tick",
    )
    .await;
    cron.expect("added again", added("tick")).await;
    new.remove(0).disconnect().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !cron.has_seen(removed("tick")),
        "the observer was withdrawn with a replica still owning it"
    );
    assert_eq!(
        t.engine.observers.get("tick").map(|o| o.state()),
        Some(iii::protocol::ObserverState::Active)
    );
}

/// Before: a replica observing a shared spec under a second id kept an
/// orphan alias, and unobserving that id took the replica off the observer
/// it still held under the first. Now the second id is an observer of its
/// own, and unobserving it leaves the first alone.
#[tokio::test]
async fn a_replica_observing_one_spec_twice_unobserves_one() {
    let t = engine().await;
    let cron = provider(&t, "cron", "cron::on-tick").await;
    let tick = json!({ "expression": "0 * * * * * *" });
    let mut set = replica_set(&t, "jobs", &[], &["jobs::tick"], 2).await;
    observe_each(
        &mut set,
        &["tick-a", "tick-b"],
        "cron::on-tick",
        &tick,
        "jobs::tick",
    )
    .await;
    set[1]
        .observe_active(observer_of(
            "tick-b2",
            "cron::on-tick",
            tick.clone(),
            "jobs::tick",
        ))
        .await;
    set[1]
        .send(json!({ "type": "unobserve", "id": "tick-b2" }))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    cron.disconnect().await;
    set[1].state_becomes("tick-b", "pending").await;
}

/// Before: a replica observing under the same id as another replica joined
/// its observer before the registration hook and the function checks ran.
/// Now the hook is asked first, as for any observer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_joining_under_the_same_id_passes_the_registration_hook() {
    let t = spawn(Setup {
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "on_observer_registration_function_id": "test::hook",
            "expose_functions": ["match(\"jobs::*\")", "match(\"cron::*\")", "match(\"engine::*\")"]
        })),
        worker_manager: Some(json!({ "worker_name_conflict": "share" })),
        ..Setup::default()
    })
    .await;
    observe_support::in_process(
        &t.engine,
        "test::auth",
        |_| json!({ "context": { "tenant": "acme" } }),
    );
    // The first observer is allowed, every later one denied.
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = asked.clone();
    observe_support::in_process(&t.engine, "test::hook", move |_| {
        if count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            json!({})
        } else {
            Value::Null
        }
    });
    let _cron = provider(&t, "cron", "cron::on-tick").await;
    let tick = json!({ "expression": "0 * * * * * *" });
    let mut set = replica_set(&t, "jobs", &[], &["jobs::tick"], 2).await;
    set[0]
        .observe_active(observer_of(
            "tick",
            "cron::on-tick",
            tick.clone(),
            "jobs::tick",
        ))
        .await;
    let refused = set[1]
        .observe(observer_of("tick", "cron::on-tick", tick, "jobs::tick"))
        .await;
    assert_eq!(refused["error"]["code"], "FORBIDDEN", "{refused}");
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// Before: a replica at `observers.max_per_connection` joined a shared
/// observer anyway, and owned it alone once the others left. Now a share
/// counts against the limit.
#[tokio::test]
async fn a_share_counts_against_max_per_connection() {
    let t = spawn(Setup {
        observers: iii::observer::ObserversConfig {
            max_per_connection: 1,
            ..Default::default()
        },
        worker_manager: Some(json!({ "worker_name_conflict": "share" })),
        ..Setup::default()
    })
    .await;
    let _cron = provider(&t, "cron", "cron::on-tick").await;
    let mut set = replica_set(&t, "jobs", &[], &["jobs::a", "jobs::b"], 2).await;
    let every = |second: u32| json!({ "expression": format!("{second} * * * * * *") });
    set[0]
        .observe_active(observer_of("a-0", "cron::on-tick", every(1), "jobs::a"))
        .await;
    set[1]
        .observe_active(observer_of("b-1", "cron::on-tick", every(2), "jobs::b"))
        .await;
    let refused = set[1]
        .observe(observer_of("a-1", "cron::on-tick", every(1), "jobs::a"))
        .await;
    assert_eq!(refused["error"]["code"], "LIMIT_EXCEEDED", "{refused}");
}

// ── A platform worker restarting (Stop→Start) ───────────────────────────

/// The functions the http provider registers: private, taking args.
const PROVIDER_FUNCTIONS: [&str; 2] = ["http::on-request", "http::on-other"];

/// A connection named `iii-http` (`observe.v2`) registering
/// [`PROVIDER_FUNCTIONS`].
async fn http_provider(t: &TestEngine) -> Client {
    let mut provider = connect_with(t, "iii-http", OBSERVE_V2).await;
    for id in PROVIDER_FUNCTIONS {
        provider
            .register_function_with(json!({
                "type": "registerfunction",
                "id": id,
                "private": true,
                "args_format": { "type": "object" },
            }))
            .await;
    }
    provider
}

fn owner_of(t: &TestEngine, function_id: &str) -> Option<uuid::Uuid> {
    t.engine.function_owner("default", function_id)
}

/// The frames announcing observer `id` to a host: an `observeradded`, or a
/// `functionregistered` listing it.
fn announces(id: &'static str) -> impl Fn(&Value) -> bool {
    move |f| {
        (f["type"] == "observeradded" && f["observer"]["id"] == id)
            || (f["type"] == "functionregistered"
                && f["observers"]
                    .as_array()
                    .is_some_and(|observers| observers.iter().any(|o| o["id"] == id)))
    }
}

/// The http provider restarts: the new connection
/// registers its private functions while the old one lives, and joins their
/// replicas (before: it was refused them, and hosted them once the old one
/// left); the old one leaves, unregistering each first (`graceful`) or just
/// dropping. Before: no one registered them again, and every route
/// answered `function_not_found` until someone restarted the pod. Now the
/// new connection hosts each of them, the route's observer stays one, and
/// a request reaches the route. Returns how long the functions had no host.
async fn the_http_provider_restarts(graceful: bool) -> Duration {
    let t = engine().await;
    let mut old = http_provider(&t).await;
    for id in PROVIDER_FUNCTIONS {
        registered(&t.engine, "default", id).await;
    }
    let mut app = connect(&t, "app", true).await;
    app.register_function("app::orders").await;
    registered(&t.engine, "default", "app::orders").await;
    app.observe_active(observer_of(
        "obs-route",
        "http::on-request",
        json!({ "method": "GET", "path": "/orders" }),
        "app::orders",
    ))
    .await;
    old.expect("observeradded", added("obs-route")).await;

    // The new connection joins the replicas of each: they are private, and
    // each replica calls its own.
    let mut new = http_provider(&t).await;
    for id in PROVIDER_FUNCTIONS {
        assert!(
            eventually(|| t.engine.function_replicas("default", id) == 2).await,
            "the new connection never joined {id}"
        );
    }
    assert!(!new.has_seen(|f| f["type"] == "registrationrejected"));
    assert_eq!(owner_of(&t, "http::on-request"), Some(old.worker_id));

    let started = Instant::now();
    if graceful {
        for id in PROVIDER_FUNCTIONS {
            old.send(json!({ "type": "unregisterfunction", "id": id }))
                .await;
        }
        old.disconnect().await;
    } else {
        drop(old);
    }
    let rehosted = tokio::time::timeout(Duration::from_secs(5), async {
        while PROVIDER_FUNCTIONS
            .iter()
            .any(|id| owner_of(&t, id) != Some(new.worker_id))
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    let without_host = started.elapsed();
    assert!(
        rehosted.is_ok(),
        "the new connection never hosted {:?}",
        PROVIDER_FUNCTIONS.map(|id| owner_of(&t, id))
    );

    // The route's observer: one, announced once to the new host.
    new.expect("the route's observer", announces("obs-route"))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!new.has_seen(announces("obs-route")), "announced twice");
    assert!(
        !new.has_seen(removed("obs-route")),
        "removed and added again"
    );
    assert_eq!(
        t.engine.observers.get("obs-route").map(|o| o.state()),
        Some(iii::protocol::ObserverState::Active)
    );

    // A request: the new host's match hook matches the route.
    new.send(json!({
        "type": "invocationsobserved",
        "items": [{
            "function_id": "http::on-request",
            "invocation_id": uuid::Uuid::new_v4().to_string(),
            "matched": ["obs-route"],
            "status": "success",
            "input": { "method": "GET", "path": "/orders" },
            "output_is_input": true,
            "started_at_ms": 1,
            "duration_ms": 0.25,
            "observe_depth": 0,
        }],
    }))
    .await;
    let activation = app.invoked("app::orders").await;
    assert_eq!(activation["data"]["input"]["path"], "/orders");
    app.reply(&activation, json!({ "status_code": 200 })).await;
    without_host
}

/// The longest the provider's functions may go without a host. Measured
/// about 2 ms on loopback; the bound leaves room for a loaded machine.
const MOST_WITHOUT_HOST: Duration = Duration::from_millis(250);

#[tokio::test]
async fn the_http_provider_restarting_hosts_its_functions_again() {
    let window = the_http_provider_restarts(true).await;
    eprintln!("graceful: no host for {window:?}");
    assert!(window < MOST_WITHOUT_HOST, "no host for {window:?}");
}

#[tokio::test]
async fn the_http_provider_dropping_hosts_its_functions_again() {
    let window = the_http_provider_restarts(false).await;
    eprintln!("dropped: no host for {window:?}");
    assert!(window < MOST_WITHOUT_HOST, "no host for {window:?}");
}

/// The host leaves, and the replica that hosts the function next has an SDK
/// that does not speak observe: its observers need no ack. Before, a new one
/// was announced to the connection that left, and failed with
/// `OWNER_TIMEOUT`.
#[tokio::test]
async fn observers_need_no_ack_when_the_next_host_does_not_speak_observe() {
    let t = engine().await;
    let mut set = replica_set(&t, "api", OBSERVE_V2, &["api::work"], 1).await;
    set.extend(replica_set_more(&t, "api", &[], "api::work", 2).await);
    let mut watcher = observed_by(&t, "watcher", "api::work", "watcher::sink").await;
    set.remove(0).disconnect().await;
    let next = set[0].worker_id;
    assert!(eventually(|| t.engine.function_owner("default", "api::work") == Some(next)).await);
    watcher
        .observe_active(json!({
            "id": "later",
            "source": { "function_id": "api::work" },
            "target": { "function_id": "watcher::sink" },
        }))
        .await;
    let call = watcher.call("api::work", json!({ "n": 1 })).await;
    set[0].serve("api::work", json!("done")).await;
    assert_eq!(watcher.result(call).await["result"], "done");
    watcher
        .expect("the activation of the new observer", |f| {
            f["type"] == "invokefunction" && f["activation"]["observer_id"] == "later"
        })
        .await;
}

/// One more replica of `name`, the `n`th to host `function`.
async fn replica_set_more(
    t: &TestEngine,
    name: &str,
    features: &[&str],
    function: &str,
    n: usize,
) -> Vec<Client> {
    let mut replica = connect_with(t, name, features).await;
    replica.register_function(function).await;
    assert!(eventually(|| replicas(t, function) == n).await);
    vec![replica]
}

/// A host that unregisters its private function while another replica serves
/// it calls it no more. Before, it still could: the function was private to
/// the connection that registered it first.
#[tokio::test]
async fn a_host_that_unregistered_its_private_function_may_not_call_it() {
    let t = engine().await;
    let private = json!({
        "type": "registerfunction", "id": "api::on-event", "private": true,
    });
    let mut a = connect_with(&t, "api", OBSERVE_V2).await;
    a.register_function_with(private.clone()).await;
    registered(&t.engine, "default", "api::on-event").await;
    let mut b = connect_with(&t, "api", OBSERVE_V2).await;
    b.register_function_with(private).await;
    assert!(eventually(|| replicas(&t, "api::on-event") == 2).await);

    a.send(json!({ "type": "unregisterfunction", "id": "api::on-event" }))
        .await;
    let next = b.worker_id;
    assert!(eventually(|| t.engine.function_owner("default", "api::on-event") == Some(next)).await);
    let id = a.call("api::on-event", json!({})).await;
    assert_eq!(a.result(id).await["error"]["code"], "FORBIDDEN");
    // The replica that hosts it calls it.
    let id = b.call("api::on-event", json!({})).await;
    b.serve("api::on-event", json!("event")).await;
    assert_eq!(b.result(id).await["result"], "event");
}

/// Two replicas ask for the same observer, and the registration hook sends
/// each to a target of its own: each keeps its observer. Before, the second
/// shared the first one's, and ran activations of a target the hook had not
/// given it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replicas_the_hook_answers_differently_do_not_share_an_observer() {
    let t = spawn(Setup {
        rbac: Some(json!({
            "auth_function_id": "test::auth",
            "on_observer_registration_function_id": "test::hook",
            "expose_functions": ["match(\"jobs::*\")", "match(\"cron::*\")", "match(\"engine::*\")"]
        })),
        worker_manager: Some(json!({ "worker_name_conflict": "share" })),
        ..Setup::default()
    })
    .await;
    observe_support::in_process(
        &t.engine,
        "test::auth",
        |_| json!({ "context": { "tenant": "acme" } }),
    );
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = asked.clone();
    observe_support::in_process(&t.engine, "test::hook", move |_| {
        let target = match count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => "jobs::first",
            _ => "jobs::second",
        };
        json!({ "target_function_id": target })
    });
    let _cron = provider(&t, "cron", "cron::on-tick").await;
    let tick = json!({ "expression": "0 * * * * * *" });
    let functions = ["jobs::tick", "jobs::first", "jobs::second"];
    let mut set = replica_set(&t, "jobs", &[], &functions, 2).await;
    observe_each(
        &mut set,
        &["tick-a", "tick-b"],
        "cron::on-tick",
        &tick,
        "jobs::tick",
    )
    .await;
    let targets = ["tick-a", "tick-b"].map(|id| {
        let observer = t.engine.observers.get(id);
        observer.map(|observer| observer.target.1.clone())
    });
    assert_eq!(
        targets,
        [Some("jobs::first".into()), Some("jobs::second".into())]
    );
}
