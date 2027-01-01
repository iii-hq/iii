// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `engine::workers::handover` end to end, on a listener that refuses a second
//! worker of the same name (the default): the supervisor opens a handover,
//! starts the replacement beside the worker, and completes it.

mod observe_support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use iii::{
    engine::{EngineTrait, Handler, RegisterFunctionRequest},
    function::FunctionResult,
    observer::ObserversConfig,
};
use observe_support::{
    Client, TestEngine, connect, connect_query, connect_v2, eventually, in_process, registered,
    spawn_engine, spawn_engine_with, unrestricted_listener,
};
use serde_json::{Value, json};
use uuid::Uuid;

const HANDOVER: &str = "engine::workers::handover";

async fn engine() -> TestEngine {
    spawn_engine(ObserversConfig::default()).await
}

fn rejected(frame: &Value) -> bool {
    frame["type"] == "registrationrejected"
}

async fn open(supervisor: &mut Client, name: &str, timeout_ms: u64) -> Value {
    let call = supervisor
        .call(
            HANDOVER,
            json!({
                "action": "open", "name": name,
                "replacement": "next", "timeout_ms": timeout_ms,
            }),
        )
        .await;
    supervisor.result(call).await
}

async fn opened(supervisor: &mut Client, name: &str) -> String {
    let answer = open(supervisor, name, 30_000).await;
    answer["result"]["handover_id"]
        .as_str()
        .unwrap_or_else(|| panic!("open answered {answer}"))
        .to_string()
}

async fn complete(supervisor: &mut Client, id: &str, drain_ms: u64) -> Uuid {
    supervisor
        .call(
            HANDOVER,
            json!({
                "action": "complete", "handover_id": id,
                "timeout_ms": 4_000, "drain_timeout_ms": drain_ms,
            }),
        )
        .await
}

/// Connects and says it replaces `name`, as `III_ISOLATION` makes a worker say.
async fn announce_replacement(port: u16, name: &str) -> Client {
    let next = Client::open(port, name).await;
    replaces(next, name).await
}

async fn replaces(next: Client, name: &str) -> Client {
    replaces_with(next, name, observe_support::OBSERVE_V1).await
}

async fn replaces_with(next: Client, name: &str, features: &[&str]) -> Client {
    let more = json!({ "isolation": "handover:next", "features": features });
    announces(next, name, more).await
}

/// Registers `worker` as `name`, with `more` in what it says of itself.
async fn announces(mut worker: Client, name: &str, more: Value) -> Client {
    let mut data = json!({
        "runtime": "test", "version": "0.25.0", "name": name,
        // Only a worker with a process is listed.
        "pid": std::process::id(),
        "features": observe_support::OBSERVE_V1,
    });
    let more = more.as_object().cloned().unwrap_or_default();
    data.as_object_mut().unwrap().extend(more);
    worker
        .send(json!({
            "type": "invokefunction",
            "function_id": "engine::workers::register",
            "data": data,
            "action": { "type": "void" },
        }))
        .await;
    worker
}

/// What a worker declares so that the engine gives it calls with limits.
const TAKES_LIMITS: [&str; 4] = [
    "observe.v1",
    "local-dispatch.v1",
    "fx.context.v1",
    "fx.publication.v1",
];

/// Effect sets that open each read, and with `unknown` a function that does not say what it does.
fn reads(unknown: bool) -> Value {
    let mut effect_set = json!({
        "name": "reads", "grade": "self-declared", "effects": { "read": "all", "connects": "all" },
    });
    if unknown {
        effect_set["unknown"] = json!("all");
    }
    json!({ "allowed_effects": [effect_set] })
}

/// A second `svc`, waiting for the name with `functions` queued.
async fn replacement(t: &TestEngine, functions: &[&str]) -> Client {
    let mut next = announce_replacement(t.port, "svc").await;
    for id in functions {
        next.register_function(id).await;
    }
    next
}

fn holds_name(t: &TestEngine, worker: &Client) -> bool {
    t.engine
        .worker_registry
        .get_worker_name(&worker.worker_id)
        .as_deref()
        == Some("svc")
}

/// The replacement takes the name and the functions; the call the old worker
/// was running is answered by it, and only then does the handover complete.
#[tokio::test]
async fn a_replacement_takes_over_and_the_old_worker_finishes_its_call() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut caller = connect(&t, "caller", true).await;
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    old.register_function("svc::dropped").await;
    registered(&t.engine, "default", "svc::dropped").await;

    let running = caller.call("svc::run", json!({ "n": 1 })).await;
    let invoke = old.invoked("svc::run").await;

    let id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &["svc::run", "svc::added"]).await;
    let completing = complete(&mut supervisor, &id, 5_000).await;
    assert!(
        eventually(|| holds_name(&t, &next)).await,
        "the replacement takes the name with the old worker still connected"
    );
    assert!(!next.has_seen(rejected));
    registered(&t.engine, "default", "svc::added").await;

    // New calls go to the replacement while the old one is still busy.
    let call = caller.call("svc::run", json!({ "n": 2 })).await;
    let served = next.invoked("svc::run").await;
    next.reply(&served, json!({ "by": "next" })).await;
    assert_eq!(caller.result(call).await["result"]["by"], "next");
    assert!(
        !supervisor.has_seen(|frame| frame["invocation_id"] == completing.to_string()),
        "the handover waits for the call the old worker is running"
    );

    old.reply(&invoke, json!({ "by": "old" })).await;
    assert_eq!(caller.result(running).await["result"]["by"], "old");
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    assert_eq!(done["result"]["unfinished_calls"], 0);
    assert_eq!(
        done["result"]["functions_left_out"],
        json!(["svc::dropped"]),
        "what nobody serves any more is said: {done}"
    );
    assert_eq!(done["result"]["worker_id"], next.worker_id.to_string());
    assert_eq!(
        done["result"]["previous_worker_id"],
        old.worker_id.to_string()
    );

    let gone = caller.call("svc::dropped", json!({})).await;
    assert!(
        !caller.result(gone).await["error"].is_null(),
        "a function the replacement does not register goes with the old worker"
    );
    old.disconnect().await;
    let call = caller.call("svc::run", json!({ "n": 3 })).await;
    let served = next.invoked("svc::run").await;
    next.reply(&served, json!({ "by": "next" })).await;
    assert_eq!(
        caller.result(call).await["result"]["by"],
        "next",
        "the old connection closing takes nothing from the replacement"
    );
}

/// Calls made without a pause through the whole handover are all answered.
#[tokio::test]
async fn no_call_fails_during_a_handover() {
    let t = engine().await;
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    let caller = connect(&t, "caller", true).await;
    calls_through_a_handover(&t, vec![caller], old, replacement(&t, &["svc::run"])).await;
}

/// Calls with limits too, which run only where the engine said that it has the registration.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_call_with_limits_fails_during_a_handover() {
    let serving = |t: &TestEngine| {
        let port = t.port;
        async move {
            let more = json!({ "features": TAKES_LIMITS, "isolation": "handover:next" });
            let mut worker = announces(Client::open(port, "svc").await, "svc", more).await;
            let effects = json!({ "list": [], "grade": "declared", "laws": [] });
            worker
                .register_function_with(json!({
                    "type": "registerfunction", "id": "svc::run", "effects": effects,
                    "publication_id": Uuid::new_v4(),
                }))
                .await;
            worker
        }
    };
    for _ in 0..5 {
        let t = engine().await;
        let old = serving(&t).await;
        let mut callers = Vec::new();
        for n in 0..4 {
            let name = format!("caller{n}");
            let caller = Client::open(t.port, &name).await;
            callers.push(announces(caller, &name, json!({ "fx": reads(false) })).await);
        }
        calls_through_a_handover(&t, callers, old, serving(&t)).await;
    }
}

/// Hands `svc` over from `old` to `next` while `callers` call `svc::run`: no call fails.
async fn calls_through_a_handover(
    t: &TestEngine,
    callers: Vec<Client>,
    old: Client,
    next: impl Future<Output = Client>,
) {
    let mut supervisor = connect(t, "supervisor", true).await;
    registered(&t.engine, "default", "svc::run").await;

    let (stop, stopped) = tokio::sync::watch::channel(false);
    let serve = |mut worker: Client, by: &'static str| {
        let mut stopped = stopped.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stopped.changed() => break,
                    frame = worker.recv() => match frame {
                        Some(frame) if frame["type"] == "invokefunction" => {
                            worker.reply(&frame, json!({ "by": by })).await;
                        }
                        Some(_) => {}
                        None => break,
                    },
                }
            }
        })
    };
    let calling = Arc::new(AtomicBool::new(true));
    let calls = callers.into_iter().map(|mut caller| {
        let until = calling.clone();
        tokio::spawn(async move {
            let mut answers = Vec::new();
            while until.load(Ordering::Relaxed) {
                let call = caller.call("svc::run", json!({})).await;
                answers.push(caller.result(call).await);
            }
            answers
        })
    });
    let calls: Vec<_> = calls.collect();

    let serving_old = serve(old, "old");
    let id = opened(&mut supervisor, "svc").await;
    let serving_next = serve(next.await, "next");
    let completing = complete(&mut supervisor, &id, 5_000).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The last call is answered before the workers go.
    calling.store(false, Ordering::Relaxed);
    let mut answers = Vec::new();
    for calls in calls {
        answers.extend(calls.await.unwrap());
    }
    stop.send_replace(true);
    serving_old.await.unwrap();
    serving_next.await.unwrap();
    let failed: Vec<(usize, &Value)> = answers
        .iter()
        .enumerate()
        .filter(|(_, a)| !a["error"].is_null())
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} calls failed: {:?}",
        failed.len(),
        answers.len(),
        failed.first()
    );
    for by in ["old", "next"] {
        assert!(
            answers.iter().any(|a| a["result"]["by"] == by),
            "{by} answered some of {} calls",
            answers.len()
        );
    }
}

fn invoked(frame: &Value) -> bool {
    frame["type"] == "invokefunction"
}

/// Ids as an SDK gives them: a new one for each observer of each process.
const OLD: &str = "0b0e8b0c-54a5-4c5e-9d52-6a3c4a1f0001";
const NEXT: &str = "0b0e8b0c-54a5-4c5e-9d52-6a3c4a1f0002";

/// An observer the replacement registers again is the same one: the worker
/// that hosts the observed function hears nothing, and what it says of the
/// observer, under the id it knows, reaches the replacement, which hears the
/// id it gave.
#[tokio::test]
async fn an_observer_changes_hands_without_its_host_hearing_of_it() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut source = connect(&t, "source", true).await;
    source.register_function("source::event").await;
    registered(&t.engine, "default", "source::event").await;
    let observe = |id: &str| json!({ "type": "observe", "id": id, "source": { "function_id": "source::event" }, "target": { "function_id": "svc::on" } });

    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::on").await;
    old.observe_active(observe(OLD)).await;
    source
        .expect("the old observer", |f| f["type"] == "observeradded")
        .await;

    let id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &["svc::on"]).await;
    next.send(observe(NEXT)).await;
    let completing = complete(&mut supervisor, &id, 5_000).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    let answer = next
        .expect("its observeresult", |f| f["type"] == "observeresult")
        .await;
    assert_eq!(answer["id"], NEXT, "{answer}");
    assert_eq!(answer["state"], "active", "{answer}");

    // An event the host matched, and a call it makes through the observer.
    let mut caller = connect(&t, "caller", true).await;
    let call = caller.call("source::event", json!({})).await;
    let invoke = source.invoked("source::event").await;
    source.reply_matched(&invoke, json!({}), &[OLD]).await;
    caller.result(call).await;
    let event = next.invoked("svc::on").await;
    assert_eq!(event["activation"]["observer_id"], NEXT, "{event}");
    let through = source
        .call_with(
            "svc::on",
            json!({}),
            json!({ "activation": { "observer_id": OLD } }),
        )
        .await;
    let invoke = next.invoked("svc::on").await;
    next.reply(&invoke, json!({ "ok": true })).await;
    assert_eq!(source.result(through).await["result"]["ok"], true);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!next.has_seen(invoked), "each runs once");
    assert!(!old.has_seen(invoked), "not through the old worker");
    let of_observers = |f: &Value| f["type"] == "observeradded" || f["type"] == "observerremoved";
    assert!(!source.has_seen(of_observers), "the host hears nothing");

    // The old worker has it no more, and its last frames change nothing.
    old.send(json!({ "type": "unobserve", "id": OLD })).await;
    old.disconnect().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(t.engine.observers.len(), 1);
    // The replacement disposes of it by the id it gave.
    next.send(json!({ "type": "unobserve", "id": NEXT })).await;
    let removed = source
        .expect("its removal", |f| f["type"] == "observerremoved")
        .await;
    assert_eq!(removed["id"], OLD, "{removed}");
    assert!(eventually(|| t.engine.observers.is_empty()).await);
}

/// What the replacement registers another way, under the same id or not,
/// takes the place of what the old worker had.
#[tokio::test]
async fn an_observer_registered_another_way_replaces_the_old_one() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut source = connect(&t, "source", true).await;
    source.register_function("source::event").await;
    registered(&t.engine, "default", "source::event").await;
    let observe = |id: &str, version: u64| json!({ "type": "observe", "id": id, "source": { "function_id": "source::event" }, "target": { "function_id": "svc::on" }, "metadata": { "version": version } });

    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::on").await;
    old.observe_active(observe("stable", 1)).await;
    old.observe_active(observe("dropped", 1)).await;
    // Another worker's stable id is not for the replacement to take.
    let mut other = connect(&t, "other", true).await;
    other.register_function("other::on").await;
    other
        .observe_active(json!({ "type": "observe", "id": "theirs", "source": { "function_id": "source::event" }, "target": { "function_id": "other::on" } }))
        .await;

    let id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &["svc::on"]).await;
    next.send(observe("stable", 2)).await;
    next.send(observe("theirs", 2)).await;
    let completing = complete(&mut supervisor, &id, 5_000).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    let refused = next
        .expect("the refusal", |f| {
            f["type"] == "observeresult" && f["id"] == "theirs"
        })
        .await;
    assert_eq!(refused["state"], "error", "{refused}");
    let version = |id: &str| {
        t.engine
            .observers
            .get(id)
            .filter(|observer| observer.is_active())
            .and_then(|observer| observer.metadata.clone())
    };
    assert!(eventually(|| version("stable") == Some(json!({ "version": 2 }))).await);
    assert!(eventually(|| version("dropped").is_none()).await);
    assert!(t.engine.observers.get("theirs").unwrap().is_active());

    let mut caller = connect(&t, "caller", true).await;
    let call = caller.call("source::event", json!({})).await;
    let invoke = source.invoked("source::event").await;
    source.reply_matched(&invoke, json!({}), &["stable"]).await;
    caller.result(call).await;
    next.invoked("svc::on").await;
    assert!(!old.has_seen(invoked), "not through the old worker");
}

/// Giving up, or running out of time, refuses the replacement and leaves the
/// worker as it was.
#[tokio::test]
async fn a_handover_that_does_not_complete_changes_nothing() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut caller = connect(&t, "caller", true).await;
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;

    let mut id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &["svc::run"]).await;
    // Once its replacement is waiting, nobody else opens one.
    let ready = json!({ "action": "ready", "handover_id": id, "timeout_ms": 2_000 });
    let asked = supervisor.call(HANDOVER, ready).await;
    supervisor.result(asked).await;
    let other = json!({ "action": "open", "name": "svc", "replacement": "other" });
    let asked = supervisor.call(HANDOVER, other).await;
    let second = supervisor.result(asked).await;
    // Its own supervisor renews it.
    id = opened(&mut supervisor, "svc").await;
    assert_eq!(second["error"]["code"], "HANDOVER_IN_PROGRESS", "{second}");
    let cancel = supervisor
        .call(HANDOVER, json!({ "action": "cancel", "handover_id": id }))
        .await;
    let cancelled = supervisor.result(cancel).await;
    assert_eq!(cancelled["result"]["status"], "cancelled", "{cancelled}");
    next.expect("the refusal", rejected).await;
    let late = complete(&mut supervisor, &id, 0).await;
    let late = supervisor.result(late).await;
    assert_eq!(late["error"]["code"], "HANDOVER_NOT_FOUND", "{late}");

    let expiring = open(&mut supervisor, "svc", 300).await;
    assert_eq!(expiring["result"]["status"], "open", "{expiring}");
    let mut next = replacement(&t, &["svc::run"]).await;
    next.expect("the refusal", rejected).await;

    let id = opened(&mut supervisor, "svc").await;
    let nobody = supervisor
        .call(
            HANDOVER,
            json!({ "action": "complete", "handover_id": id, "timeout_ms": 200 }),
        )
        .await;
    let nobody = supervisor.result(nobody).await;
    assert_eq!(nobody["error"]["code"], "HANDOVER_TIMEOUT", "{nobody}");

    let missing = open(&mut supervisor, "nobody", 1_000).await;
    assert_eq!(missing["error"]["code"], "HANDOVER_NO_HOLDER", "{missing}");

    assert!(holds_name(&t, &old));
    let call = caller.call("svc::run", json!({})).await;
    let invoke = old.invoked("svc::run").await;
    old.reply(&invoke, json!({ "by": "old" })).await;
    assert_eq!(caller.result(call).await["result"]["by"], "old");
}

/// `ready` waits for the replacement and moves nothing; completing then does not wait for it
/// again, even for one that registers less than the worker it replaces.
#[tokio::test]
async fn ready_waits_for_the_replacement_and_moves_nothing() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    old.register_function("svc::dropped").await;
    registered(&t.engine, "default", "svc::dropped").await;
    let id = opened(&mut supervisor, "svc").await;
    let ready = json!({ "action": "ready", "handover_id": id, "timeout_ms": 200 });
    let nobody = supervisor.call(HANDOVER, ready).await;
    let nobody = supervisor.result(nobody).await;
    assert_eq!(nobody["error"]["code"], "HANDOVER_TIMEOUT", "{nobody}");

    let next = replacement(&t, &["svc::run"]).await;
    let ready = json!({ "action": "ready", "handover_id": id, "timeout_ms": 5_000 });
    let call = supervisor.call(HANDOVER, ready).await;
    let answer = supervisor.result(call).await;
    assert_eq!(answer["result"]["status"], "ready", "{answer}");
    assert_eq!(answer["result"]["worker_id"], next.worker_id.to_string());
    assert!(holds_name(&t, &old));
    let call = supervisor.call("svc::run", json!({})).await;
    let invoke = old.invoked("svc::run").await;
    old.reply(&invoke, json!({ "by": "old" })).await;
    assert_eq!(supervisor.result(call).await["result"]["by"], "old");

    let started = std::time::Instant::now();
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    // Without the answer `ready` got, a smaller worker is watched for 2 s.
    assert!(started.elapsed() < Duration::from_secs(1), "{started:?}");
    assert!(holds_name(&t, &next));
}

/// The worker dies while its replacement is starting: the name stays free
/// until completing gives it to the replacement.
#[tokio::test]
async fn a_worker_that_dies_during_the_handover_is_replaced_all_the_same() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;

    let id = opened(&mut supervisor, "svc").await;
    let next = replacement(&t, &["svc::run"]).await;
    old.disconnect().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!holds_name(&t, &next));
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    assert_eq!(done["result"]["worker_id"], next.worker_id.to_string());
    assert!(holds_name(&t, &next));
}

/// The worker comes back, or its supervisor starts it again, while the
/// replacement waits: it has the name as ever, and it is the one replaced.
#[tokio::test]
async fn a_worker_that_comes_back_during_the_handover_is_still_the_one_replaced() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let old = connect(&t, "svc", true).await;
    let id = opened(&mut supervisor, "svc").await;
    let next = replacement(&t, &["svc::run"]).await;
    let ready = json!({ "action": "ready", "handover_id": id, "timeout_ms": 2_000 });
    let asked = supervisor.call(HANDOVER, ready).await;
    let answer = supervisor.result(asked).await;
    assert_eq!(answer["result"]["status"], "ready", "{answer}");

    old.disconnect().await;
    let back = connect(&t, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &back)).await);
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["worker_id"], next.worker_id.to_string());
    assert_eq!(
        done["result"]["previous_worker_id"],
        back.worker_id.to_string()
    );
    assert!(holds_name(&t, &next));

    // Told apart from a handover that never moved.
    let cancel = json!({ "action": "cancel", "handover_id": id });
    let asked = supervisor.call(HANDOVER, cancel).await;
    let answer = supervisor.result(asked).await;
    assert_eq!(answer["result"]["status"], "completed", "{answer}");
}

/// With no token, as a `start-first` restart opens it, the next worker of the name is the
/// replacement, on a listener that refuses a second worker.
#[tokio::test]
async fn a_handover_with_no_token_takes_the_next_worker_of_the_name() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let old = connect(&t, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &old)).await);
    let open = json!({ "action": "open", "name": "svc", "timeout_ms": 30_000 });
    let asked = supervisor.call(HANDOVER, open).await;
    let answer = supervisor.result(asked).await;
    let id = answer["result"]["handover_id"]
        .as_str()
        .unwrap()
        .to_string();
    // Its `register` is answered only once the name is its own.
    let mut next = Client::open(t.port, "svc").await;
    next.announce(true).await;
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["worker_id"], next.worker_id.to_string());
    assert!(holds_name(&t, &next));
}

/// The token is for the engine alone: the worker is listed as it would be without it.
#[tokio::test]
async fn a_replacement_is_not_listed_with_its_token() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let old = connect(&t, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &old)).await);
    let id = opened(&mut supervisor, "svc").await;
    let next = replacement(&t, &[]).await;
    let completing = complete(&mut supervisor, &id, 0).await;
    supervisor.result(completing).await;
    let listed = supervisor.call("engine::workers::list", json!({})).await;
    let listed = supervisor.result(listed).await;
    let worker = listed["result"]["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|worker| worker["id"] == next.worker_id.to_string())
        .unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(worker["isolation"], Value::Null, "{worker}");
}

/// A replaced worker that reconnects stays replaced: it does not take the name back while its
/// replacement is away.
#[tokio::test]
async fn a_replaced_worker_that_reconnects_does_not_take_the_name_back() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let old = connect(&t, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &old)).await);
    let id = opened(&mut supervisor, "svc").await;
    let next = replacement(&t, &[]).await;
    let completing = complete(&mut supervisor, &id, 0).await;
    supervisor.result(completing).await;

    next.disconnect().await;
    let previous = (old.worker_id, old.reattach_token.clone());
    old.disconnect().await;
    let mut back = Client::connect_with(t.port, "svc", true, Some(previous)).await;
    back.expect("the refusal", rejected).await;
    assert!(!holds_name(&t, &back));

    // Nor on the next connection.
    let previous = (back.worker_id, back.reattach_token.clone());
    back.disconnect().await;
    let mut again = Client::connect_with(t.port, "svc", true, Some(previous)).await;
    again.expect("the refusal", rejected).await;
    assert!(!holds_name(&t, &again));
}

/// The replacement drops and comes back: it reattaches, and replays the
/// observer it took over under the id it gave.
#[tokio::test]
async fn an_observer_that_changed_hands_survives_a_reconnect() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut source = connect(&t, "source", true).await;
    source.register_function("source::event").await;
    registered(&t.engine, "default", "source::event").await;
    let observe = |id: &str| json!({ "type": "observe", "id": id, "source": { "function_id": "source::event" }, "target": { "function_id": "svc::on" } });

    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::on").await;
    old.observe_active(observe(OLD)).await;
    let id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &["svc::on"]).await;
    next.send(observe(NEXT)).await;
    let completing = complete(&mut supervisor, &id, 5_000).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");

    let previous = (next.worker_id, next.reattach_token.clone());
    next.disconnect().await;
    let mut back = Client::connect_with(t.port, "svc", true, Some(previous)).await;
    back.register_function("svc::on").await;
    let answer = back.observe(observe(NEXT)).await;
    assert_eq!(answer["id"], NEXT, "{answer}");
    let active = || {
        t.engine
            .observers
            .get(NEXT)
            .is_some_and(|observer| observer.is_active())
    };
    assert!(eventually(active).await);
    assert_eq!(t.engine.observers.len(), 1, "it is not created again");

    let mut caller = connect(&t, "caller", true).await;
    let call = caller.call("source::event", json!({})).await;
    let invoke = source.invoked("source::event").await;
    source.reply_matched(&invoke, json!({}), &[OLD]).await;
    caller.result(call).await;
    back.invoked("svc::on").await;
}

/// Ids the worker's author chose say which observer each is, whatever a
/// version observes with them.
#[tokio::test]
async fn stable_ids_that_swap_functions_keep_every_observer() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut source = connect(&t, "source", true).await;
    for id in ["source::a", "source::b", "source::c"] {
        source.register_function(id).await;
        registered(&t.engine, "default", id).await;
    }
    let observe = |id: &str, function: &str| json!({ "type": "observe", "id": id, "source": { "function_id": function }, "target": { "function_id": "svc::on" } });

    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::on").await;
    for (id, function) in [("0", "source::a"), ("1", "source::b"), ("2", "source::c")] {
        old.observe_active(observe(id, function)).await;
    }
    let id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &["svc::on"]).await;
    // The first one is gone, and the others moved up.
    next.send(observe("0", "source::b")).await;
    next.send(observe("1", "source::c")).await;
    let completing = complete(&mut supervisor, &id, 5_000).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");

    let observed = |id: &str| {
        t.engine
            .observers
            .get(id)
            .filter(|observer| observer.is_active())
            .map(|observer| observer.function.1.clone())
    };
    assert!(eventually(|| observed("0").as_deref() == Some("source::b")).await);
    assert!(eventually(|| observed("1").as_deref() == Some("source::c")).await);
    assert!(eventually(|| observed("2").is_none()).await);
    next.send(json!({ "type": "unobserve", "id": "0" })).await;
    assert!(eventually(|| observed("0").is_none()).await);
}

/// The worker replaced is the one whose function is observed: a call it was
/// running is an event like any other, and so is one its replacement runs
/// before it has indexed the observers.
#[tokio::test]
async fn calls_of_a_replaced_worker_reach_the_observers_of_its_function() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut caller = connect(&t, "caller", true).await;
    let mut watcher = connect(&t, "watcher", true).await;
    watcher.register_function("watcher::on").await;
    let mut old = connect_v2(&t, "svc").await;
    old.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;
    watcher
        .observe_active(json!({ "type": "observe", "id": "watching", "source": { "function_id": "svc::run" }, "target": { "function_id": "watcher::on" } }))
        .await;

    let running = caller.call("svc::run", json!({ "n": 1 })).await;
    let invoke = old.invoked("svc::run").await;
    let id = opened(&mut supervisor, "svc").await;
    let next = Client::open(t.port, "svc").await;
    next.manual_acks();
    let mut next = replaces_with(next, "svc", &["observe.v1", "observe.v2"]).await;
    next.register_function("svc::run").await;
    let completing = complete(&mut supervisor, &id, 5_000).await;
    assert!(eventually(|| holds_name(&t, &next)).await);
    next.expect("the function's observers", |f| {
        f["type"] == "functionregistered"
    })
    .await;

    let call = caller.call("svc::run", json!({ "n": 2 })).await;
    let served = next.invoked("svc::run").await;
    next.reply(&served, json!({ "by": "next" })).await;
    assert_eq!(caller.result(call).await["result"]["by"], "next");
    let event = watcher.invoked("watcher::on").await;
    assert!(event.to_string().contains("next"), "{event}");

    old.reply(&invoke, json!({ "by": "old" })).await;
    assert_eq!(caller.result(running).await["result"]["by"], "old");
    let event = watcher.invoked("watcher::on").await;
    assert!(event.to_string().contains("\"old\""), "{event}");
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!watcher.has_seen(invoked), "one event for each call");
}

/// A replacement that has its name announced and registers nothing yet is
/// still starting: the worker it replaces serves until it does.
#[tokio::test]
async fn a_replacement_that_has_registered_nothing_is_waited_for() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;

    let id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &[]).await;
    let completing = complete(&mut supervisor, &id, 0).await;
    tokio::time::sleep(Duration::from_millis(2_600)).await;
    assert!(!holds_name(&t, &next), "it is not done starting");
    let call = supervisor.call("svc::run", json!({})).await;
    let invoke = old.invoked("svc::run").await;
    old.reply(&invoke, json!({ "by": "old" })).await;
    assert_eq!(supervisor.result(call).await["result"]["by"], "old");
    next.register_function("svc::run").await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    assert_eq!(done["result"]["functions_left_out"], Value::Null, "{done}");
    assert!(holds_name(&t, &next));
}

/// A worker name is only what a connection declares: during a handover
/// another principal is refused it as at any time, and a session opens a
/// handover only where it may register a worker.
#[tokio::test]
async fn only_the_same_principal_replaces_a_worker() {
    let rbac = json!({
        "auth_function_id": "test::auth",
        "expose_functions": ["match(\"engine::workers::*\")"]
    });
    let t = spawn_engine_with(ObserversConfig::default(), Some(rbac)).await;
    let trusted = unrestricted_listener(&t).await;
    in_process(&t.engine, "test::auth", |input| {
        let user = &input["query_params"]["user"];
        match user.as_array() {
            Some(_) => json!({ "context": { "user": user } }),
            None => json!({ "context": { "scoped": true }, "namespaces": { "mine": [] } }),
        }
    });
    let mut supervisor = Client::connect(trusted, "supervisor", true).await;
    let old = Client::connect(trusted, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &old)).await);

    let id = opened(&mut supervisor, "svc").await;
    let mallory = Client::open_query(t.port, "svc", "user=mallory").await;
    let mut mallory = replaces(mallory, "svc").await;
    mallory.expect("the refusal", rejected).await;
    let next = announce_replacement(trusted, "svc").await;
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["worker_id"], next.worker_id.to_string());

    let alice = connect_query(&t, "hers", true, "user=alice").await;
    let id = opened(&mut supervisor, "hers").await;
    let hers = Client::open_query(t.port, "hers", "user=alice").await;
    let hers = replaces(hers, "hers").await;
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["worker_id"], hers.worker_id.to_string());
    drop(alice);

    let mut scoped = Client::open_query(t.port, "scoped", "").await;
    let refused = open(&mut scoped, "svc", 1_000).await;
    assert_eq!(refused["error"]["code"], "FORBIDDEN", "{refused}");
    // Nor does it end or complete one that it learnt the id of.
    let id = opened(&mut supervisor, "svc").await;
    for action in ["ready", "cancel", "complete"] {
        let asked = json!({ "action": action, "handover_id": id });
        let asked = scoped.call(HANDOVER, asked).await;
        let refused = scoped.result(asked).await;
        assert_eq!(refused["error"]["code"], "FORBIDDEN", "{action}: {refused}");
    }
}

/// A handover that ended leaves no timer behind, however long it was to stay open.
#[tokio::test]
async fn an_ended_handover_leaves_no_task() {
    const TIMES: usize = 200;
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let old = connect(&t, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &old)).await);
    let tasks = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    let before = tasks();
    for _ in 0..TIMES {
        // The second one renews the first.
        opened(&mut supervisor, "svc").await;
        let renewed = open(&mut supervisor, "svc", u64::MAX).await;
        let id = &renewed["result"]["handover_id"];
        let cancel = json!({ "action": "cancel", "handover_id": id });
        let asked = supervisor.call(HANDOVER, cancel).await;
        assert_eq!(
            supervisor.result(asked).await["result"]["status"],
            "cancelled"
        );
    }
    assert!(
        eventually(|| tasks() < before + TIMES / 10).await,
        "{}",
        tasks()
    );
}

/// Who has `rbac` neither ends nor starts a handover of another principal's worker, and does not
/// decide when its name moves.
#[tokio::test]
async fn another_principal_has_no_part_in_a_handover() {
    let rbac = json!({ "auth_function_id": "test::auth", "expose_functions": ["match(\"*\")"] });
    let t = spawn_engine_with(ObserversConfig::default(), Some(rbac)).await;
    let trusted = unrestricted_listener(&t).await;
    in_process(
        &t.engine,
        "test::auth",
        |input| json!({ "context": { "user": input["query_params"]["user"] } }),
    );
    let mut supervisor = Client::connect(trusted, "supervisor", true).await;
    let alice = connect_query(&t, "svc", true, "user=alice").await;
    assert!(eventually(|| holds_name(&t, &alice)).await);
    let id = opened(&mut supervisor, "svc").await;

    let mut bob = connect_query(&t, "bob", true, "user=bob").await;
    let refused = open(&mut bob, "svc", 60_000).await;
    assert_eq!(refused["error"]["code"], "HANDOVER_OTHER_PRINCIPAL");
    for action in ["ready", "cancel", "complete"] {
        let asked = json!({ "action": action, "handover_id": id });
        let asked = bob.call(HANDOVER, asked).await;
        let refused = bob.result(asked).await;
        assert_eq!(
            refused["error"]["code"], "HANDOVER_OTHER_PRINCIPAL",
            "{action}: {refused}"
        );
    }

    let next = Client::open_query(t.port, "svc", "user=alice").await;
    let next = replaces(next, "svc").await;
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(
        done["result"]["worker_id"],
        next.worker_id.to_string(),
        "{done}"
    );
    // Her own supervisor replaces her worker.
    let mut hers = connect_query(&t, "hers", true, "user=alice").await;
    opened(&mut hers, "svc").await;
}

/// The holder leaves once its replacement waits, and another principal takes the free name: the
/// replacement does not get it.
#[tokio::test]
async fn a_replacement_takes_no_name_from_another_principal() {
    let rbac = json!({ "auth_function_id": "test::auth", "expose_functions": ["match(\"*\")"] });
    let t = spawn_engine_with(ObserversConfig::default(), Some(rbac)).await;
    let trusted = unrestricted_listener(&t).await;
    in_process(
        &t.engine,
        "test::auth",
        |input| json!({ "context": { "user": input["query_params"]["user"] } }),
    );
    let mut supervisor = Client::connect(trusted, "supervisor", true).await;
    let alice = connect_query(&t, "svc", true, "user=alice").await;
    let id = opened(&mut supervisor, "svc").await;
    let next = Client::open_query(t.port, "svc", "user=alice").await;
    let mut next = replaces(next, "svc").await;
    next.register_function("svc::run").await;
    let gone = alice.worker_id;
    alice.disconnect().await;
    let left = || t.engine.worker_registry.get_worker(&gone).is_none();
    assert!(eventually(left).await);
    let mut bob = connect_query(&t, "svc", true, "user=bob").await;
    bob.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;

    let completing = complete(&mut supervisor, &id, 0).await;
    let refused = supervisor.result(completing).await;
    assert_eq!(refused["error"]["code"], "FORBIDDEN", "{refused}");
    assert!(holds_name(&t, &bob));
    let call = supervisor.call("svc::run", json!({})).await;
    let served = bob.invoked("svc::run").await;
    bob.reply(&served, json!({ "by": "bob" })).await;
    assert_eq!(supervisor.result(call).await["result"]["by"], "bob");
}

/// The worker drops and comes back before its replacement has registered: it has the name as
/// ever, it is not taken for the replacement, and it is the one replaced.
#[tokio::test]
async fn a_worker_that_comes_back_is_not_taken_for_its_replacement() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let old = connect(&t, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &old)).await);
    let id = opened(&mut supervisor, "svc").await;
    old.disconnect().await;
    let back = connect(&t, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &back)).await);

    let completing = complete(&mut supervisor, &id, 0).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !supervisor.has_seen(|frame| frame["invocation_id"] == completing.to_string()),
        "the replacement has not arrived"
    );
    let mut next = announce_replacement(t.port, "svc").await;
    next.register_function("svc::run").await;
    let done = supervisor.result(completing).await;
    assert_eq!(
        done["result"]["worker_id"],
        next.worker_id.to_string(),
        "{done}"
    );
    assert_eq!(
        done["result"]["previous_worker_id"],
        back.worker_id.to_string()
    );
    assert!(holds_name(&t, &next));
}

/// The other order: the replacement is waiting when the worker drops. It does not take the free
/// name by itself, so the worker that comes back gets it.
#[tokio::test]
async fn a_waiting_replacement_does_not_take_a_name_that_comes_free() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let old = connect(&t, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &old)).await);
    let id = opened(&mut supervisor, "svc").await;
    let mut next = announce_replacement(t.port, "svc").await;
    next.register_function("svc::run").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    old.disconnect().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!holds_name(&t, &next));
    let back = connect(&t, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &back)).await);
    assert!(!next.has_seen(rejected));

    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(
        done["result"]["worker_id"],
        next.worker_id.to_string(),
        "{done}"
    );
    assert_eq!(
        done["result"]["previous_worker_id"],
        back.worker_id.to_string()
    );
    assert!(holds_name(&t, &next));
}

/// A registration hook that holds the registration of one function until told to go on.
#[derive(Clone)]
struct Hook {
    /// The function to hold, `None` to let everything through.
    holding: Arc<std::sync::Mutex<Option<&'static str>>>,
    entered: Arc<AtomicBool>,
    release: Arc<tokio::sync::Notify>,
}

/// A listener with that hook. Returns the engine, a port without it and the hook.
async fn engine_with_registration_hook(config: ObserversConfig) -> (TestEngine, u16, Hook) {
    let rbac = json!({
        "auth_function_id": "test::auth",
        "expose_functions": ["match(\"*\")"],
        "on_function_registration_function_id": "test::hook",
    });
    let t = spawn_engine_with(config, Some(rbac)).await;
    let trusted = unrestricted_listener(&t).await;
    in_process(
        &t.engine,
        "test::auth",
        |_| json!({ "context": { "user": "svc" } }),
    );
    let hook = Hook {
        holding: Default::default(),
        entered: Default::default(),
        release: Default::default(),
    };
    let held = hook.clone();
    t.engine.register_function_handler(
        RegisterFunctionRequest {
            function_id: "test::hook".into(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
        },
        Handler::new(move |input: Value| {
            let held = held.clone();
            async move {
                let holding = *held.holding.lock().unwrap();
                if holding.is_some() && input["function_id"].as_str() == holding {
                    held.entered.store(true, Ordering::SeqCst);
                    held.release.notified().await;
                }
                FunctionResult::Success(Some(json!({})))
            }
        }),
    );
    (t, trusted, hook)
}

/// A registration that takes long to apply is waited for: until then the worker being replaced
/// keeps the function, and the handover is not complete.
#[tokio::test]
async fn a_registration_slow_to_apply_is_waited_for() {
    let (t, trusted, hook) = engine_with_registration_hook(ObserversConfig::default()).await;
    let mut supervisor = Client::connect(trusted, "supervisor", true).await;
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;

    let id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &["svc::run"]).await;
    *hook.holding.lock().unwrap() = Some("svc::run");
    let completing = complete(&mut supervisor, &id, 0).await;
    assert!(eventually(|| hook.entered.load(Ordering::SeqCst)).await);
    tokio::time::sleep(Duration::from_millis(10_500)).await;
    assert!(
        !supervisor.has_seen(|frame| frame["invocation_id"] == completing.to_string()),
        "the replacement's registration has not applied"
    );
    let call = supervisor.call("svc::run", json!({})).await;
    let running = old.invoked("svc::run").await;
    old.reply(&running, json!({ "by": "old" })).await;
    assert_eq!(supervisor.result(call).await["result"]["by"], "old");

    hook.release.notify_one();
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    let call = supervisor.call("svc::run", json!({})).await;
    let served = next.invoked("svc::run").await;
    next.reply(&served, json!({ "by": "next" })).await;
    assert_eq!(supervisor.result(call).await["result"]["by"], "next");
}

/// An observer the replacement is refused for a limit leaves the one it would replace as it
/// was, for as long as the replaced worker has it.
#[tokio::test]
async fn an_observer_refused_to_the_replacement_leaves_the_old_one_active() {
    let config = ObserversConfig {
        max_per_connection: 1,
        ..Default::default()
    };
    let (t, trusted, hook) = engine_with_registration_hook(config).await;
    let mut supervisor = Client::connect(trusted, "supervisor", true).await;
    let mut source = Client::connect(trusted, "source", true).await;
    source.register_function("source::event").await;
    registered(&t.engine, "default", "source::event").await;
    let observe = |id: &str, version: u64| json!({ "type": "observe", "id": id, "source": { "function_id": "source::event" }, "target": { "function_id": "svc::on" }, "metadata": { "version": version } });

    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::on").await;
    old.observe_active(observe("stable", 1)).await;

    let id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &["svc::on"]).await;
    next.send(observe("first", 2)).await;
    next.send(observe("stable", 2)).await;
    // Its hook holds the handover while the registrations before it are in.
    next.register_function("svc::slow").await;
    *hook.holding.lock().unwrap() = Some("svc::slow");
    let completing = complete(&mut supervisor, &id, 0).await;
    let refused = next
        .expect("the refusal", |f| {
            f["type"] == "observeresult" && f["id"] == "stable"
        })
        .await;
    assert_eq!(refused["error"]["code"], "LIMIT_EXCEEDED", "{refused}");
    assert!(eventually(|| hook.entered.load(Ordering::SeqCst)).await);
    assert!(
        t.engine
            .observers
            .get("stable")
            .is_some_and(|observer| observer.is_active()),
        "the old observer stays until the handover ends"
    );
    hook.release.notify_one();
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
}

/// An observer of a replaced worker's function is active while its successor takes it in, and
/// no longer: a successor that never acks it fails it, as any host does.
#[tokio::test]
async fn an_observer_the_successor_never_acks_does_not_stay_active() {
    let t = spawn_engine(ObserversConfig {
        owner_ack_timeout_ms: 1_000,
        ..Default::default()
    })
    .await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut watcher = connect(&t, "watcher", true).await;
    watcher.register_function("watcher::on").await;
    let mut old = connect_v2(&t, "svc").await;
    old.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;
    watcher
        .observe_active(json!({ "type": "observe", "id": "watching", "source": { "function_id": "svc::run" }, "target": { "function_id": "watcher::on" } }))
        .await;

    let id = opened(&mut supervisor, "svc").await;
    let next = Client::open(t.port, "svc").await;
    next.manual_acks();
    let mut next = replaces_with(next, "svc", &["observe.v1", "observe.v2"]).await;
    next.register_function("svc::run").await;
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    let watching = t.engine.observers.get("watching").unwrap();
    assert!(
        watching.is_active(),
        "no gap while the successor takes it in"
    );
    assert!(
        eventually(|| !watching.is_active()).await,
        "it was never acked"
    );
}

/// A replaced worker answers for the functions it had, not for those only its replacement has.
#[tokio::test]
async fn a_replaced_worker_has_no_say_on_what_only_its_replacement_serves() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut watcher = connect(&t, "watcher", true).await;
    watcher.register_function("watcher::on").await;
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;

    let id = opened(&mut supervisor, "svc").await;
    let next = replacement(&t, &["svc::run", "svc::new"]).await;
    let completing = complete(&mut supervisor, &id, 5_000).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    watcher
        .observe_active(json!({ "type": "observe", "id": "new", "source": { "function_id": "svc::new" }, "target": { "function_id": "watcher::on" } }))
        .await;

    let through = old
        .call_with(
            "watcher::on",
            json!({}),
            json!({ "activation": { "observer_id": "new" } }),
        )
        .await;
    let refused = old.result(through).await;
    assert_eq!(refused["error"]["code"], "NOT_FUNCTION_OWNER", "{refused}");
    assert!(!watcher.has_seen(invoked));
    next.disconnect().await;
}

/// A replacement that leaves while what it registers is still applying leaves the worker it was
/// to replace with its functions, and the handover does not answer that it completed.
#[tokio::test]
async fn a_replacement_that_leaves_while_it_registers_takes_no_more_functions() {
    let (t, trusted, hook) = engine_with_registration_hook(ObserversConfig::default()).await;
    let mut supervisor = Client::connect(trusted, "supervisor", true).await;
    let mut old = connect(&t, "svc", true).await;
    for function in ["svc::held", "svc::run"] {
        old.register_function(function).await;
        registered(&t.engine, "default", function).await;
    }

    let id = opened(&mut supervisor, "svc").await;
    let next = replacement(&t, &["svc::held", "svc::run"]).await;
    *hook.holding.lock().unwrap() = Some("svc::held");
    let completing = complete(&mut supervisor, &id, 0).await;
    assert!(eventually(|| hook.entered.load(Ordering::SeqCst)).await);
    next.disconnect().await;

    let done = supervisor.result(completing).await;
    assert_eq!(done["error"]["code"], "HANDOVER_REPLACEMENT_LOST", "{done}");
    let call = supervisor.call("svc::run", json!({})).await;
    let running = old.invoked("svc::run").await;
    old.reply(&running, json!({ "by": "old" })).await;
    assert_eq!(supervisor.result(call).await["result"]["by"], "old");

    // The name moved before it left, and a cancel says so.
    let cancel = supervisor
        .call(
            "engine::workers::handover",
            json!({ "action": "cancel", "handover_id": id }),
        )
        .await;
    let answer = supervisor.result(cancel).await;
    assert_eq!(answer["result"]["status"], "completed", "{answer}");
    hook.release.notify_one();
}

#[tokio::test]
async fn the_schema_does_not_require_what_an_answer_leaves_out() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let ask = supervisor
        .call(
            "engine::functions::info",
            json!({ "function_id": HANDOVER }),
        )
        .await;
    let info = supervisor.result(ask).await;
    let required = &info["result"]["response_schema"]["required"];
    assert_eq!(required, &json!(["handover_id", "status"]), "{info}");
}

/// The worker's own id for an observer it took over, wherever the engine gives it.
#[tokio::test]
async fn a_worker_is_described_with_the_ids_of_its_observers() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut source = connect(&t, "source", true).await;
    source.register_function("source::event").await;
    registered(&t.engine, "default", "source::event").await;
    let observe = |id: &str| {
        json!({
            "type": "observe", "id": id,
            "source": { "function_id": "source::event" }, "target": { "function_id": "svc::on" },
        })
    };
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::on").await;
    old.observe_active(observe(OLD)).await;
    let id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &["svc::on"]).await;
    next.send(observe(NEXT)).await;
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    assert_eq!(t.engine.observers.created_by(next.worker_id), [NEXT]);
}

/// What a replacement registers while it waits is held to the limit of any worker that waits.
#[tokio::test]
async fn a_waiting_replacement_that_queues_too_much_is_closed() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    opened(&mut supervisor, "svc").await;
    let mut next = announce_replacement(t.port, "svc").await;
    let text = "x".repeat(4 << 20);
    for n in 0..17 {
        next.send(json!({
            "type": "registerfunction", "id": format!("svc::f{n}"), "description": text,
        }))
        .await;
    }
    let closed = || {
        let workers = &t.engine.worker_registry;
        workers.get_worker(&next.worker_id).is_none()
    };
    assert!(eventually(closed).await);
}

/// `svc` was replaced while it runs a call of `svc::run`, and `svc::tick`, which `ticks`
/// observes, moved too. Its call has not been answered.
struct Draining {
    t: TestEngine,
    watcher: Client,
    old: Client,
    next: Client,
    /// Their calls are running.
    _waiting: [Client; 2],
}

async fn draining(private: bool) -> Draining {
    draining_watched_by(private, json!({})).await
}

/// [`draining`], with `more` in what the watcher says of itself.
async fn draining_watched_by(private: bool, mut more: Value) -> Draining {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    more["features"] = json!(TAKES_LIMITS);
    let watcher = Client::open(t.port, "watcher").await;
    let mut watcher = announces(watcher, "watcher", more).await;
    watcher
        .register_function_with(json!({
            "type": "registerfunction", "id": "watcher::on", "publication_id": Uuid::new_v4(),
        }))
        .await;
    let tick = json!({ "type": "registerfunction", "id": "svc::tick", "private": private });
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    old.register_function_with(tick.clone()).await;
    registered(&t.engine, "default", "svc::tick").await;
    watcher
        .observe_active(json!({
            "type": "observe", "id": "ticks",
            "source": { "function_id": "svc::tick" }, "target": { "function_id": "watcher::on" },
        }))
        .await;
    let mut caller = connect(&t, "caller", true).await;
    caller.call("svc::run", json!({})).await;
    old.invoked("svc::run").await;

    let id = opened(&mut supervisor, "svc").await;
    let mut next = replacement(&t, &["svc::run"]).await;
    next.register_function_with(tick).await;
    complete(&mut supervisor, &id, 20_000).await;
    serves_tick(&mut next).await;
    Draining {
        t,
        watcher,
        old,
        next,
        _waiting: [supervisor, caller],
    }
}

/// Waits until calls of `svc::tick` go to `worker`: it is told so.
async fn serves_tick(worker: &mut Client) {
    let told = |f: &Value| f["type"] == "functionregistered" && f["id"] == "svc::tick";
    worker.expect("svc::tick registered", told).await;
}

/// A report that `svc::tick` ran in the worker that sends it, with input `n`.
fn ticked(n: u64) -> Value {
    json!({ "type": "invocationsobserved", "items": [{
        "function_id": "svc::tick", "invocation_id": Uuid::new_v4().to_string(),
        "matched": ["ticks"], "status": "success", "input": { "n": n }, "output": {},
        "started_at_ms": 1_760_350_000_000u64, "duration_ms": 0.25,
    }] })
}

/// A call the replaced worker is running may need its private function.
#[tokio::test]
async fn a_replaced_worker_still_calls_its_private_functions() {
    let mut d = draining(true).await;
    let call = d.old.call("svc::tick", json!({})).await;
    let served = d.next.invoked("svc::tick").await;
    d.next.reply(&served, json!({ "by": "next" })).await;
    assert_eq!(d.old.result(call).await["result"]["by"], "next");
}

/// The replacement's connection drops and comes back while the worker it replaced finishes: the
/// calls of the replaced one still reach the observers of its functions.
#[tokio::test]
async fn a_replacement_that_reconnects_loses_no_event_of_the_old_worker() {
    let mut d = draining(false).await;
    let previous = (d.next.worker_id, d.next.reattach_token.clone());
    d.next.disconnect().await;
    let mut back = Client::connect_with(d.t.port, "svc", true, Some(previous)).await;
    back.register_function("svc::tick").await;
    serves_tick(&mut back).await;
    let active = || {
        let observer = d.t.engine.observers.get("ticks");
        observer.is_some_and(|observer| observer.is_active())
    };
    assert!(eventually(active).await);
    d.old.send(ticked(1)).await;
    d.watcher.invoked("watcher::on").await;
}

/// Once its replacement is gone the name is free, and another principal may take it: what the
/// replaced worker could still do with its functions ends there.
#[tokio::test]
async fn a_replaced_worker_has_no_part_in_another_principals_functions() {
    let rbac = json!({ "auth_function_id": "test::auth", "expose_functions": ["match(\"*\")"] });
    let t = spawn_engine_with(ObserversConfig::default(), Some(rbac)).await;
    let trusted = unrestricted_listener(&t).await;
    in_process(
        &t.engine,
        "test::auth",
        |input| json!({ "context": { "user": input["query_params"]["user"] } }),
    );
    let tick = json!({ "type": "registerfunction", "id": "svc::tick", "private": true });
    let mut supervisor = Client::connect(trusted, "supervisor", true).await;
    let mut watcher = Client::connect(trusted, "watcher", true).await;
    watcher.register_function("watcher::on").await;
    let mut alice = connect_query(&t, "svc", true, "user=alice").await;
    alice.register_function_with(tick.clone()).await;
    registered(&t.engine, "default", "svc::tick").await;
    watcher
        .observe_active(json!({
            "type": "observe", "id": "ticks",
            "source": { "function_id": "svc::tick" }, "target": { "function_id": "watcher::on" },
        }))
        .await;
    let id = opened(&mut supervisor, "svc").await;
    let next = Client::open_query(t.port, "svc", "user=alice").await;
    let mut next = replaces(next, "svc").await;
    next.register_function_with(tick.clone()).await;
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    let gone = next.worker_id;
    next.disconnect().await;
    let left = || t.engine.worker_registry.get_worker(&gone).is_none();
    assert!(eventually(left).await);

    let mut bob = connect_query(&t, "svc", true, "user=bob").await;
    bob.register_function_with(tick).await;
    serves_tick(&mut bob).await;
    let active = || {
        let observer = t.engine.observers.get("ticks");
        observer.is_some_and(|observer| observer.is_active())
    };
    assert!(eventually(active).await);

    // Its report is read before its call, which is answered: bob's comes after.
    alice.send(ticked(1)).await;
    let call = alice.call("svc::tick", json!({})).await;
    let answer = alice.result(call).await;
    assert_eq!(answer["error"]["code"], "FORBIDDEN", "{answer}");
    bob.send(ticked(2)).await;
    let event = watcher.invoked("watcher::on").await;
    assert_eq!(event["data"]["input"]["n"], 2, "{event}");
}

/// The effect sets of a replacement are in force before it takes the name: what it registers is not
/// held back by them, and none of its calls runs without them.
#[tokio::test]
async fn a_replacement_brings_its_own_effect_sets() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut other = connect(&t, "other", true).await;
    other.register_function("other::write").await;
    registered(&t.engine, "default", "other::write").await;
    let mut old = connect(&t, "svc", true).await;
    old.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;
    let call = old.call("other::write", json!({})).await;
    let served = other.invoked("other::write").await;
    other.reply(&served, json!({ "by": "other" })).await;
    assert_eq!(old.result(call).await["result"]["by"], "other");

    let id = opened(&mut supervisor, "svc").await;
    let next = Client::open(t.port, "svc").await;
    let more = json!({ "isolation": "handover:next", "fx": reads(false) });
    let mut next = announces(next, "svc", more).await;
    next.register_function("svc::run").await;
    let completing = complete(&mut supervisor, &id, 1_000).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    let call = next.call("other::write", json!({})).await;
    let denied = next.result(call).await;
    assert_eq!(denied["error"]["code"], "FX_DENIED", "{denied}");
}

/// `ready` names the effect sets that the replacement has, for a supervisor that gives the name only to
/// one that took them.
#[tokio::test]
async fn ready_names_the_effect_sets_of_the_replacement() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let _old = connect(&t, "svc", true).await;
    for (more, allowed_effects) in [
        (json!({ "isolation": "handover:next" }), Value::Null),
        (
            json!({ "isolation": "handover:next", "fx": reads(false) }),
            json!([reads(false)["allowed_effects"][0]["name"]]),
        ),
    ] {
        let id = opened(&mut supervisor, "svc").await;
        let next = Client::open(t.port, "svc").await;
        let next = announces(next, "svc", more).await;
        let ready = json!({ "action": "ready", "handover_id": id, "timeout_ms": 4_000 });
        let asked = supervisor.call(HANDOVER, ready).await;
        let answer = supervisor.result(asked).await;
        assert_eq!(answer["result"]["status"], "ready", "{answer}");
        assert_eq!(
            answer["result"]["fx_allowed_effects"], allowed_effects,
            "{answer}"
        );
        next.disconnect().await;
    }
}

/// What it calls before it has the name has its limits too.
#[tokio::test]
async fn a_waiting_replacement_is_held_to_its_effect_sets() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut other = connect(&t, "other", true).await;
    other.register_function("other::write").await;
    registered(&t.engine, "default", "other::write").await;
    let _old = connect(&t, "svc", true).await;

    opened(&mut supervisor, "svc").await;
    let next = Client::open(t.port, "svc").await;
    let more = json!({ "isolation": "handover:next", "fx": reads(false) });
    let mut next = announces(next, "svc", more).await;
    let call = next.call("other::write", json!({})).await;
    let denied = next.result(call).await;
    assert_eq!(denied["error"]["code"], "FX_DENIED", "{denied}");
    assert!(!holds_name(&t, &next));
}

/// A replaced worker stays connected while it ends its calls. Who asks for the worker by its name
/// gets the one that has the name: Compose reads there if the new process took its effect sets.
#[tokio::test]
async fn a_replaced_worker_is_not_described_in_place_of_its_replacement() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut first = connect(&t, "svc", true).await;
    first.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;
    let mut connected = vec![first];
    for _ in 0..5 {
        let id = opened(&mut supervisor, "svc").await;
        let next = replacement(&t, &["svc::run"]).await;
        let completing = complete(&mut supervisor, &id, 0).await;
        let done = supervisor.result(completing).await;
        assert_eq!(done["result"]["status"], "completed", "{done}");
        let info = supervisor
            .call("engine::workers::info", json!({ "name": "svc" }))
            .await;
        let info = supervisor.result(info).await;
        assert_eq!(
            info["result"]["worker"]["id"],
            next.worker_id.to_string(),
            "{info}"
        );
        connected.push(next);
    }
}

/// An observer that the effect sets of the old worker refused goes by the effect sets of the replacement as
/// soon as that one has it.
#[tokio::test]
async fn an_observer_that_changes_hands_goes_by_the_new_effect_sets() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut source = connect(&t, "source", true).await;
    source.register_function("source::event").await;
    registered(&t.engine, "default", "source::event").await;
    let observe = |id: &str| json!({ "type": "observe", "id": id, "source": { "function_id": "source::event" }, "target": { "function_id": "other::write" } });

    let old = Client::open(t.port, "svc").await;
    let mut old = announces(old, "svc", json!({ "fx": reads(false) })).await;
    old.register_function("svc::run").await;
    assert_eq!(old.observe(observe(OLD)).await["state"], "pending");
    let mut other = connect(&t, "other", true).await;
    other.register_function("other::write").await;
    old.expect("the refusal of the effect sets", |f| {
        f["type"] == "observerstatechanged" && f["reason"]["code"] == "FX_DENIED"
    })
    .await;

    let id = opened(&mut supervisor, "svc").await;
    let mut next = announce_replacement(t.port, "svc").await;
    next.register_function("svc::run").await;
    next.send(observe(NEXT)).await;
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await;
    assert_eq!(done["result"]["status"], "completed", "{done}");
    let observers = &t.engine.observers;
    let active = || observers.get(OLD).is_some_and(|o| o.is_active());
    assert!(eventually(active).await, "the replacement has no limits");
}

/// A worker with effect sets gets what a replaced worker still reports, and what it calls through its
/// observer: the worker of that name is the one that the effect sets let it read.
#[tokio::test]
async fn an_observer_with_effect_sets_hears_a_replaced_worker_to_its_end() {
    let mut d = draining_watched_by(false, json!({ "fx": reads(true) })).await;
    let active = || {
        let observer = d.t.engine.observers.get("ticks");
        observer.is_some_and(|observer| observer.is_active())
    };
    assert!(eventually(active).await);
    d.old.send(ticked(1)).await;
    let event = d.watcher.invoked("watcher::on").await;
    assert_eq!(event["data"]["input"]["n"], 1, "{event}");

    let through = json!({ "activation": { "observer_id": "ticks" } });
    let call = d.old.call_with("watcher::on", json!({}), through).await;
    let served = d.watcher.invoked("watcher::on").await;
    d.watcher.reply(&served, json!({ "ok": true })).await;
    let answer = d.old.result(call).await;
    assert_eq!(answer["result"]["ok"], true, "{answer}");
}

/// A worker is listed with each function it was refused once, and no more once it serves it.
#[tokio::test]
async fn a_refused_function_is_listed_until_it_is_served() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let mut other = connect(&t, "other", true).await;
    other.register_function("shared::run").await;
    registered(&t.engine, "default", "shared::run").await;
    let mut svc = Client::open(t.port, "svc").await;
    svc.send(json!({
        "type": "invokefunction", "function_id": "engine::workers::register",
        "data": { "runtime": "test", "version": "0.28.0", "name": "svc", "pid": 1 },
        "action": { "type": "void" },
    }))
    .await;
    assert!(eventually(|| holds_name(&t, &svc)).await);
    for _ in 0..3 {
        svc.register_function("shared::run").await;
    }
    let mut refused = async || {
        let asked = supervisor.call("engine::workers::list", json!({})).await;
        let answer = supervisor.result(asked).await;
        let workers = answer["result"]["workers"].as_array().unwrap();
        let svc = workers.iter().find(|worker| worker["name"] == "svc");
        svc.unwrap_or_else(|| panic!("{answer}"))["refused_functions"].clone()
    };
    while refused().await == Value::Null {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let listed = refused().await;
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
    let gone = other.worker_id;
    other.disconnect().await;
    let left = || t.engine.worker_registry.get_worker(&gone).is_none();
    assert!(eventually(left).await);
    svc.register_function("shared::run").await;
    registered(&t.engine, "default", "shared::run").await;
    assert_eq!(refused().await, Value::Null);
}

/// A listener where each user is its own principal and registers under a prefix of its own,
/// and the supervisor on the trusted one.
async fn users(expose: Value) -> (TestEngine, Client) {
    let rbac = json!({ "auth_function_id": "test::auth", "expose_functions": expose });
    let t = spawn_engine_with(ObserversConfig::default(), Some(rbac)).await;
    let trusted = unrestricted_listener(&t).await;
    in_process(&t.engine, "test::auth", |input| {
        let user = &input["query_params"]["user"];
        let mut answer = json!({ "context": { "user": user } });
        // Each parameter is a list.
        if let Some(prefix) = input["query_params"]["prefix"].get(0) {
            answer["function_registration_prefix"] = prefix.clone();
        }
        answer
    });
    let supervisor = Client::connect(trusted, "supervisor", true).await;
    (t, supervisor)
}

/// `ready` tells a session with limits nothing of a function it may not see: alice registers
/// only under `alice::`, and learns who serves `secret::run`.
#[tokio::test]
async fn ready_says_nothing_of_a_function_the_session_may_not_see() {
    let expose = json!(["match(\"engine::*\")", "match(\"alice::*\")"]);
    let (t, mut supervisor) = users(expose).await;
    supervisor.register_function("secret::run").await;
    registered(&t.engine, "default", "secret::run").await;
    const ALICE: &str = "user=alice&prefix=alice";
    let mut alice = connect_query(&t, "svc", true, ALICE).await;
    assert!(eventually(|| holds_name(&t, &alice)).await);

    // The control: neither the list nor a registration says that the function is there.
    let asked = alice.call("engine::functions::list", json!({})).await;
    let listed = alice.result(asked).await;
    assert!(listed["result"]["functions"].is_array(), "{listed}");
    assert!(!listed.to_string().contains("secret::run"), "{listed}");
    alice.register_function("secret::run").await;
    registered(&t.engine, "default", "alice::secret::run").await;
    assert!(!alice.has_seen(|frame| frame["type"] == "registrationrejected"));

    let id = opened(&mut alice, "svc").await;
    let next = Client::open_query(t.port, "svc", ALICE).await;
    let mut next = replaces(next, "svc").await;
    next.register_function("secret::run").await;
    let asked = json!({ "action": "ready", "handover_id": id, "timeout_ms": 5_000 });
    let asked = alice.call(HANDOVER, asked).await;
    let ready = alice.result(asked).await;
    assert_eq!(ready["result"]["status"], "ready", "{ready}");
    let contested = &ready["result"]["contested_functions"];
    assert!(contested.is_null() || contested == &json!([]), "{ready}");
}

/// A supervisor whose worker is away opens the handover of the free name. The worker comes back
/// before the replacement asks for the name, and `complete` moves it all the same.
#[tokio::test]
async fn a_handover_of_a_free_name_replaces_whoever_takes_it_first() {
    let t = engine().await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let refused = open(&mut supervisor, "svc", 60_000).await;
    assert_eq!(refused["error"]["code"], "HANDOVER_NO_HOLDER", "{refused}");
    let mut free = async |token: Option<&str>| {
        let asked = json!({
            "action": "open", "name": "svc", "replacement": token, "allow_free": true,
        });
        let asked = supervisor.call(HANDOVER, asked).await;
        supervisor.result(asked).await
    };
    // Without a token the first newcomer would be the replacement: the old worker, here.
    let refused = free(None).await;
    assert_eq!(refused["error"]["code"], "HANDOVER_NO_HOLDER", "{refused}");
    let answer = free(Some("next")).await;
    assert!(answer["result"]["worker_id"].is_null(), "{answer}");
    let id = answer["result"]["handover_id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut back = connect(&t, "svc", true).await;
    assert!(eventually(|| holds_name(&t, &back)).await);
    back.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;
    let mut next = announce_replacement(t.port, "svc").await;
    next.register_function("svc::run").await;
    let completing = complete(&mut supervisor, &id, 0).await;
    let done = supervisor.result(completing).await["result"].clone();
    assert_eq!(done["worker_id"], next.worker_id.to_string(), "{done}");
    assert_eq!(done["previous_worker_id"], back.worker_id.to_string());
    assert!(holds_name(&t, &next));
}

/// A session with limits does not keep a free name for a worker of its choice.
#[tokio::test]
async fn a_session_with_limits_opens_no_handover_of_a_free_name() {
    let (t, _supervisor) = users(json!(["match(\"*\")"])).await;
    let mut alice = connect_query(&t, "alice", true, "user=alice").await;
    let asked = json!({
        "action": "open", "name": "svc", "replacement": "next", "allow_free": true,
    });
    let asked = alice.call(HANDOVER, asked).await;
    let answer = alice.result(asked).await;
    assert_eq!(answer["error"]["code"], "HANDOVER_NO_HOLDER", "{answer}");
}

async fn pause(supervisor: &mut Client, name: &str, timeout_ms: u64, drain_ms: u64) -> Uuid {
    let input = json!({
        "action": "pause", "name": name, "timeout_ms": timeout_ms, "drain_timeout_ms": drain_ms,
    });
    supervisor.call(HANDOVER, input).await
}

async fn paused(supervisor: &mut Client, name: &str, timeout_ms: u64) -> String {
    let call = pause(supervisor, name, timeout_ms, 5_000).await;
    let answer = supervisor.result(call).await;
    assert_eq!(answer["result"]["status"], "paused", "{answer}");
    answer["result"]["handover_id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn end(supervisor: &mut Client, id: &str) -> Value {
    let input = json!({ "action": "cancel", "handover_id": id });
    let call = supervisor.call(HANDOVER, input).await;
    supervisor.result(call).await
}

/// A worker that stops before the next one starts: who calls meanwhile waits, whether it has
/// limits or not, and the call that ran is finished first.
#[tokio::test]
async fn callers_wait_for_the_next_worker_while_one_is_paused() {
    let t = engine().await;
    let serve = async |worker: &mut Client| {
        let effects = json!({ "list": [], "grade": "declared", "laws": [] });
        worker
            .register_function_with(json!({
                "type": "registerfunction", "id": "svc::run", "effects": effects,
                "publication_id": Uuid::new_v4(),
            }))
            .await;
    };
    let more = json!({ "features": TAKES_LIMITS });
    let mut old = announces(Client::open(t.port, "svc").await, "svc", more).await;
    serve(&mut old).await;
    registered(&t.engine, "default", "svc::run").await;
    let mut caller = connect(&t, "caller", false).await;
    let limited = Client::open(t.port, "limited").await;
    let mut limited = announces(limited, "limited", json!({ "fx": reads(false) })).await;
    let mut supervisor = connect(&t, "supervisor", true).await;

    let first = caller.call("svc::run", json!({})).await;
    let running = old.invoked("svc::run").await;
    let pausing = pause(&mut supervisor, "svc", 30_000, 5_000).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let second = caller.call("svc::run", json!({})).await;
    let third = limited.call("svc::run", json!({})).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!old.has_seen(invoked));
    old.reply(&running, json!({ "by": "old" })).await;
    let done = supervisor.result(pausing).await;
    assert_eq!(done["result"]["unfinished_calls"], 0, "{done}");
    assert_eq!(caller.result(first).await["result"]["by"], "old");

    drop(old);
    tokio::time::sleep(Duration::from_millis(100)).await;
    // It has the name before it serves anything, and its supervisor takes it for ready.
    let more = json!({ "features": TAKES_LIMITS });
    let mut next = announces(Client::open(t.port, "svc").await, "svc", more).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let id = done["result"]["handover_id"].as_str().unwrap();
    end(&mut supervisor, id).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    serve(&mut next).await;
    for _ in 0..2 {
        let call = next.invoked("svc::run").await;
        next.reply(&call, json!({ "by": "next" })).await;
    }
    for answer in [caller.result(second).await, limited.result(third).await] {
        assert_eq!(answer["result"]["by"], "next", "{answer}");
    }
}

/// Nobody waits for a worker that does not come.
#[tokio::test]
async fn a_pause_that_ends_lets_its_callers_go() {
    let t = engine().await;
    let mut old = connect(&t, "svc", false).await;
    old.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;
    let mut caller = connect(&t, "caller", false).await;
    let mut supervisor = connect(&t, "supervisor", true).await;

    // The same worker goes on when its supervisor changes its mind.
    let id = paused(&mut supervisor, "svc", 30_000).await;
    let call = caller.call("svc::run", json!({})).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!old.has_seen(invoked));
    assert_eq!(
        end(&mut supervisor, &id).await["result"]["status"],
        "cancelled"
    );
    let asked = old.invoked("svc::run").await;
    old.reply(&asked, json!({ "by": "old" })).await;
    assert_eq!(caller.result(call).await["result"]["by"], "old");
    let again = end(&mut supervisor, &id).await;
    assert_eq!(again["error"]["code"], "HANDOVER_NOT_FOUND", "{again}");

    // And when the time of the pause is over, nobody has to end it.
    paused(&mut supervisor, "svc", 300).await;
    drop(old);
    let call = caller.call("svc::run", json!({})).await;
    let refused = caller.result(call).await;
    assert_eq!(refused["error"]["code"], "function_not_found", "{refused}");

    let call = pause(&mut supervisor, "nobody", 300, 0).await;
    let refused = supervisor.result(call).await;
    assert!(!refused["error"].is_null(), "{refused}");
}

/// What a paused worker calls of its own does not wait, as the call it is running may need it.
#[tokio::test]
async fn a_paused_worker_still_calls_itself() {
    let t = engine().await;
    let mut old = connect(&t, "svc", false).await;
    old.register_function("svc::run").await;
    registered(&t.engine, "default", "svc::run").await;
    let mut supervisor = connect(&t, "supervisor", true).await;
    let pausing = pause(&mut supervisor, "svc", 30_000, 100).await;
    let own = old.call("svc::run", json!({})).await;
    let asked = old.invoked("svc::run").await;
    old.reply(&asked, json!({ "by": "itself" })).await;
    assert_eq!(old.result(own).await["result"]["by"], "itself");
    assert_eq!(
        supervisor.result(pausing).await["result"]["status"],
        "paused"
    );
}
