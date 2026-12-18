//! Wire-level tests for the SDK's registration replay logic.
//!
//! These tests do NOT require a running engine. They use an in-process
//! WebSocket mock (see `tests/common/mock_engine.rs`) and assert on the
//! exact frames the SDK emits during connect, reconnect, and post-connect
//! registration calls.
//!
//! The rule: on each connection a function's `registerfunction` goes out
//! once, after that connection's hello (`workerregistered`), with a
//! `publication_id` if and only if the hello lists `fx.publication.v1`.
//! Before the hello the SDK sends none: the hello replays the in-memory map.

mod common;

use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use iii_sdk::runtime::IIIConnectionState;
use iii_sdk::{
    CallRequest, Error, IIIClient, InitOptions, RegisterFunction, Source, register_worker,
};

use common::mock_engine::{MockEngine, count_register, count_type};

#[derive(Deserialize, JsonSchema)]
struct GreetInput {
    name: String,
}

fn greet(input: GreetInput) -> Result<String, Error> {
    Ok(format!("Hello, {}", input.name))
}

#[derive(Deserialize, JsonSchema)]
struct EchoInput {
    payload: Value,
}

fn echo(input: EchoInput) -> Result<Value, Error> {
    Ok(input.payload)
}

/// The engine's hello, advertising `observe.v2`.
fn hello(mock: &MockEngine) {
    mock.send_to_client(json!({
        "type": "workerregistered", "worker_id": "w-1",
        "features": ["observe.v1", "observe.v2", "local-dispatch.v1"]
    }));
}

/// The hello of an engine with `fx.publication.v1`, said first on each
/// connection by the mock.
fn publication_hello() -> Value {
    json!({
        "type": "workerregistered", "worker_id": "w-1",
        "features": PUBLICATION_ENGINE
    })
}

fn workers_register_at(msgs: &[Value]) -> Option<usize> {
    msgs.iter()
        .position(|m| m["function_id"] == "engine::workers::register")
}

/// Wait until `predicate` is satisfied, then sleep briefly and confirm it
/// still holds — guards against late-arriving duplicates.
async fn assert_stable(
    mock: &MockEngine,
    predicate: impl Fn(&[Value]) -> bool + Copy,
    grace: Duration,
    timeout: Duration,
) -> Vec<Value> {
    let _ = mock.wait_for(predicate, timeout).await;
    tokio::time::sleep(grace).await;
    let snap = mock.received_messages();
    assert!(
        predicate(&snap),
        "predicate stopped holding after grace period: {snap:#?}"
    );
    snap
}

async fn shutdown(iii: &IIIClient) {
    iii.shutdown_async().await;
}

#[tokio::test]
async fn single_function_before_connect_sends_one_registerfunction() {
    let mock = MockEngine::start_with_hello(publication_hello()).await;
    let iii = register_worker(mock.url(), InitOptions::default());

    iii.register_function("dedup::greet", RegisterFunction::new(greet));

    let msgs = assert_stable(
        &mock,
        |msgs| count_register(msgs, "registerfunction", "dedup::greet") >= 1,
        Duration::from_millis(400),
        Duration::from_secs(5),
    )
    .await;

    let count = count_register(&msgs, "registerfunction", "dedup::greet");
    assert_eq!(
        count, 1,
        "expected exactly one RegisterFunction frame, got {count}.\nframes: {msgs:#?}"
    );

    shutdown(&iii).await;
}

#[tokio::test]
async fn multiple_functions_before_connect_each_sent_once() {
    let mock = MockEngine::start_with_hello(publication_hello()).await;
    let iii = register_worker(mock.url(), InitOptions::default());

    iii.register_function("dedup::a", RegisterFunction::new(greet));
    iii.register_function("dedup::b", RegisterFunction::new(echo));
    iii.register_function("dedup::c", RegisterFunction::new(greet));

    let msgs = assert_stable(
        &mock,
        |msgs| {
            count_register(msgs, "registerfunction", "dedup::a") >= 1
                && count_register(msgs, "registerfunction", "dedup::b") >= 1
                && count_register(msgs, "registerfunction", "dedup::c") >= 1
        },
        Duration::from_millis(400),
        Duration::from_secs(5),
    )
    .await;

    for id in ["dedup::a", "dedup::b", "dedup::c"] {
        let count = count_register(&msgs, "registerfunction", id);
        assert_eq!(
            count, 1,
            "expected exactly one RegisterFunction frame for {id}, got {count}.\nframes: {msgs:#?}"
        );
    }

    shutdown(&iii).await;
}

#[tokio::test]
async fn mixed_registration_types_each_sent_once() {
    let mock = MockEngine::start().await;
    let iii = register_worker(mock.url(), InitOptions::default());

    iii.register_function("dedup::mixed::fn", RegisterFunction::new(greet));
    iii.register_function(
        "dedup::mixed::private",
        RegisterFunction::new(echo).private(),
    );
    let observer = iii.observe(Source::function("dedup::mixed::fn"), "dedup::mixed::target");

    let _ = mock
        .wait_for(
            |msgs| workers_register_at(msgs).is_some(),
            Duration::from_secs(5),
        )
        .await;
    hello(&mock);

    let msgs = assert_stable(
        &mock,
        |msgs| {
            count_register(msgs, "registerfunction", "dedup::mixed::fn") >= 1
                && count_register(msgs, "registerfunction", "dedup::mixed::private") >= 1
                && count_register(msgs, "observe", observer.id()) >= 1
        },
        Duration::from_millis(400),
        Duration::from_secs(5),
    )
    .await;

    for (ty, id) in [
        ("registerfunction", "dedup::mixed::fn"),
        ("registerfunction", "dedup::mixed::private"),
        ("observe", observer.id()),
    ] {
        assert_eq!(
            count_register(&msgs, ty, id),
            1,
            "{ty} {id} sent more than once: {msgs:#?}"
        );
    }
    let private_at = msgs
        .iter()
        .position(|m| m["type"] == "registerfunction" && m["id"] == "dedup::mixed::private")
        .unwrap();
    assert!(
        workers_register_at(&msgs).unwrap() < private_at,
        "a registration that needs observe.v2 waits for the engine's hello: {msgs:#?}"
    );

    shutdown(&iii).await;
}

#[tokio::test]
async fn register_after_connected_sends_one_frame() {
    let mock = MockEngine::start_with_hello(publication_hello()).await;
    let iii = register_worker(mock.url(), InitOptions::default());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while iii.get_connection_state() != IIIConnectionState::Connected {
        if tokio::time::Instant::now() >= deadline {
            panic!("never reached Connected state");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let _ = mock
        .wait_for(
            |msgs| count_type(msgs, "invokefunction") >= 1,
            Duration::from_secs(5),
        )
        .await;

    iii.register_function("dedup::late", RegisterFunction::new(greet));

    let msgs = assert_stable(
        &mock,
        |msgs| count_register(msgs, "registerfunction", "dedup::late") >= 1,
        Duration::from_millis(400),
        Duration::from_secs(5),
    )
    .await;

    let count = count_register(&msgs, "registerfunction", "dedup::late");
    assert_eq!(
        count, 1,
        "expected exactly one RegisterFunction frame for late registration, got {count}.\nframes: {msgs:#?}"
    );

    shutdown(&iii).await;
}

#[tokio::test]
async fn reconnect_resends_each_registration_once() {
    let mock = MockEngine::start().await;
    let iii = register_worker(mock.url(), InitOptions::default());

    iii.register_function("dedup::reconnect::a", RegisterFunction::new(greet));
    iii.register_function("dedup::reconnect::b", RegisterFunction::new(echo));
    iii.register_function(
        "dedup::reconnect::v2",
        RegisterFunction::new(echo).observable(false),
    );
    let all = |msgs: &[Value]| {
        [
            "dedup::reconnect::a",
            "dedup::reconnect::b",
            "dedup::reconnect::v2",
        ]
        .iter()
        .all(|id| count_register(msgs, "registerfunction", id) >= 1)
    };

    let _ = mock
        .wait_for(
            |msgs| workers_register_at(msgs).is_some(),
            Duration::from_secs(5),
        )
        .await;
    hello(&mock);
    let _ = assert_stable(
        &mock,
        all,
        Duration::from_millis(400),
        Duration::from_secs(5),
    )
    .await;

    mock.clear();
    mock.close_active_connection();

    let _ = mock
        .wait_for(
            |msgs| workers_register_at(msgs).is_some(),
            Duration::from_secs(10),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        count_register(
            &mock.received_messages(),
            "registerfunction",
            "dedup::reconnect::v2"
        ),
        0,
        "replayed only after the new connection's hello"
    );
    hello(&mock);
    let msgs = assert_stable(
        &mock,
        all,
        Duration::from_millis(500),
        Duration::from_secs(10),
    )
    .await;

    for id in [
        "dedup::reconnect::a",
        "dedup::reconnect::b",
        "dedup::reconnect::v2",
    ] {
        let count = count_register(&msgs, "registerfunction", id);
        assert_eq!(
            count, 1,
            "expected exactly one RegisterFunction frame for {id} on reconnect, got {count}.\nframes: {msgs:#?}"
        );
    }

    shutdown(&iii).await;
}

const PUBLICATION_ENGINE: &[&str] = &["observe.v1", "observe.v2", "fx.publication.v1"];

/// The engine's hello with `features`; `None` is the hello of a pre-0.25
/// engine, which has no `features` key.
fn hello_with(mock: &MockEngine, features: Option<&[&str]>) {
    let mut frame = json!({ "type": "workerregistered", "worker_id": "w-1" });
    if let Some(features) = features {
        frame["features"] = json!(features);
    }
    mock.send_to_client(frame);
}

async fn wait_for_announcement(mock: &MockEngine) {
    let msgs = mock
        .wait_for(
            |msgs| workers_register_at(msgs).is_some(),
            Duration::from_secs(10),
        )
        .await;
    assert!(workers_register_at(&msgs).is_some(), "no announcement");
}

/// Every frame the worker sent before it answered a ping sent now.
async fn barrier(mock: &MockEngine) -> Vec<Value> {
    let pongs = count_type(&mock.received_messages(), "pong");
    mock.send_to_client(json!({ "type": "ping" }));
    let msgs = mock
        .wait_for(
            |msgs| count_type(msgs, "pong") > pongs,
            Duration::from_secs(5),
        )
        .await;
    assert!(count_type(&msgs, "pong") > pongs, "no pong: {msgs:#?}");
    msgs
}

fn registration<'a>(msgs: &'a [Value], id: &str) -> Option<&'a Value> {
    msgs.iter()
        .find(|m| m["type"] == "registerfunction" && m["id"] == id)
}

/// Sends the hello of one connection and checks that each of `ids` went out
/// once, after it, with a `publication_id` only when `tagged`.
async fn one_registration_after_hello(
    mock: &MockEngine,
    ids: &'static [&'static str],
    features: Option<&[&str]>,
    tagged: bool,
) {
    let before = barrier(mock).await;
    hello_with(mock, features);
    let msgs = assert_stable(
        mock,
        |msgs| {
            ids.iter()
                .all(|id| count_register(msgs, "registerfunction", id) >= 1)
        },
        Duration::from_millis(400),
        Duration::from_secs(5),
    )
    .await;
    for id in ids {
        assert_eq!(
            count_register(&msgs, "registerfunction", id),
            1,
            "one registerfunction of {id} on this connection: {msgs:#?}"
        );
        let frame = registration(&msgs, id).unwrap();
        assert_eq!(
            frame["publication_id"].is_string(),
            tagged,
            "{id}: publication_id iff the hello lists fx.publication.v1: {frame:#?}"
        );
    }
    assert_eq!(
        count_type(&before, "registerfunction"),
        0,
        "no registerfunction before the hello: {before:#?}"
    );
}

/// An engine with `fx.publication.v1`: on each connection each function goes
/// out once, after the hello, with a `publication_id`. Registered before the
/// connection, after it but before the hello, and replayed on a reconnect.
#[tokio::test]
async fn publication_engine_gets_one_tagged_registration_per_function_per_connection() {
    const IDS: &[&str] = &["hello::a", "hello::b", "hello::late"];
    let mock = MockEngine::start().await;
    let iii = register_worker(mock.url(), InitOptions::default());
    iii.register_function("hello::a", RegisterFunction::new(greet));
    iii.register_function("hello::b", RegisterFunction::new(echo));
    wait_for_announcement(&mock).await;
    iii.register_function("hello::late", RegisterFunction::new(greet));
    one_registration_after_hello(&mock, IDS, Some(PUBLICATION_ENGINE), true).await;

    mock.clear();
    mock.close_active_connection();
    wait_for_announcement(&mock).await;
    one_registration_after_hello(&mock, IDS, Some(PUBLICATION_ENGINE), true).await;

    shutdown(&iii).await;
}

/// A pre-0.25 engine says hello without `features`: each function goes out
/// once, after it, without `publication_id`.
#[tokio::test]
async fn legacy_hello_gets_one_untagged_registration_per_function() {
    const IDS: &[&str] = &["legacy::a", "legacy::late"];
    let mock = MockEngine::start().await;
    let iii = register_worker(mock.url(), InitOptions::default());
    iii.register_function("legacy::a", RegisterFunction::new(greet));
    wait_for_announcement(&mock).await;
    iii.register_function("legacy::late", RegisterFunction::new(echo));
    one_registration_after_hello(&mock, IDS, None, false).await;

    mock.clear();
    mock.close_active_connection();
    wait_for_announcement(&mock).await;
    one_registration_after_hello(&mock, IDS, None, false).await;

    shutdown(&iii).await;
}

/// A call to a function of this worker never reaches the engine before that
/// function's registration on the connection: neither one queued while
/// disconnected nor one made before the hello. A call to another function
/// is not delayed.
#[tokio::test]
async fn own_function_calls_follow_their_registration() {
    const OWN: &str = "own::target";
    const OTHER: &str = "elsewhere::fn";
    let mock = MockEngine::start().await;
    let iii = register_worker(mock.url(), InitOptions::default());
    iii.register_function(OWN, RegisterFunction::new(echo));
    let call = |function_id: &'static str, n: u64| {
        let iii = iii.clone();
        tokio::spawn(async move {
            let request = CallRequest {
                timeout_ms: Some(30_000),
                ..CallRequest::new(function_id, json!({ "payload": n }))
            };
            iii.call(request).await
        })
    };
    let queued = call(OWN, 1);
    wait_for_announcement(&mock).await;
    let early = call(OWN, 2);
    let other = call(OTHER, 3);
    let is_call = |m: &Value, id: &str| m["type"] == "invokefunction" && m["function_id"] == id;

    let before = mock
        .wait_for(
            |msgs| msgs.iter().any(|m| is_call(m, OTHER)),
            Duration::from_secs(5),
        )
        .await;
    assert!(
        before.iter().any(|m| is_call(m, OTHER)),
        "a call to another function is not delayed: {before:#?}"
    );
    let before = barrier(&mock).await;
    hello_with(&mock, Some(PUBLICATION_ENGINE));
    let msgs = mock
        .wait_for(
            |msgs| msgs.iter().filter(|m| is_call(m, OWN)).count() == 2,
            Duration::from_secs(5),
        )
        .await;
    let registered_at = msgs
        .iter()
        .position(|m| m["type"] == "registerfunction" && m["id"] == OWN)
        .unwrap_or_else(|| panic!("{OWN} is never registered: {msgs:#?}"));
    let calls: Vec<usize> = msgs
        .iter()
        .enumerate()
        .filter(|(_, m)| is_call(m, OWN))
        .map(|(at, _)| at)
        .collect();
    assert_eq!(calls.len(), 2, "both calls reach the engine: {msgs:#?}");
    assert_eq!(
        count_register(&msgs, "registerfunction", OWN),
        1,
        "one registerfunction of {OWN}: {msgs:#?}"
    );
    assert!(
        calls.iter().all(|&at| at > registered_at),
        "each call follows the registration: {msgs:#?}"
    );
    assert!(
        !before
            .iter()
            .any(|m| is_call(m, OWN) || m["type"] == "registerfunction"),
        "nothing of {OWN} before the hello: {before:#?}"
    );

    for task in [queued, early, other] {
        task.abort();
    }
    shutdown(&iii).await;
}

/// The frames of `id` the engine got, in order: its registrations and
/// unregistrations.
fn frames_of<'a>(msgs: &'a [Value], id: &str) -> Vec<&'a str> {
    msgs.iter()
        .filter(|m| m["id"] == id)
        .filter_map(|m| m["type"].as_str())
        .collect()
}

/// Answers a call of the engine to `id` and returns the worker's result.
async fn invoke(mock: &MockEngine, id: &str, data: Value) -> Value {
    let invocation_id = "00000000-0000-4000-8000-000000000042";
    mock.send_to_client(json!({
        "type": "invokefunction", "invocation_id": invocation_id,
        "function_id": id, "data": data
    }));
    let is_result =
        |m: &Value| m["type"] == "invocationresult" && m["invocation_id"] == invocation_id;
    let msgs = mock
        .wait_for(|msgs| msgs.iter().any(is_result), Duration::from_secs(5))
        .await;
    let result = msgs.iter().find(|m| is_result(m));
    result
        .unwrap_or_else(|| panic!("no result of {id}: {msgs:#?}"))
        .clone()
}

/// A function unregistered and registered again before the hello: the
/// engine has nothing of it from this connection, so it gets no
/// `unregisterfunction`, then one `registerfunction` from the hello, and
/// the new handler answers.
#[tokio::test]
async fn unregistered_and_registered_again_before_the_hello_stays_registered() {
    const ID: &str = "again::f";
    let mock = MockEngine::start().await;
    let iii = register_worker(mock.url(), InitOptions::default());
    let first = iii.register_function(ID, RegisterFunction::new(greet));
    wait_for_announcement(&mock).await;
    first.unregister();
    iii.register_function(ID, RegisterFunction::new(echo));
    hello_with(&mock, Some(PUBLICATION_ENGINE));
    let msgs = assert_stable(
        &mock,
        |msgs| count_register(msgs, "registerfunction", ID) >= 1,
        Duration::from_millis(400),
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        frames_of(&msgs, ID),
        ["registerfunction"],
        "one registration, no unregistration: {msgs:#?}"
    );
    let result = invoke(&mock, ID, json!({ "payload": 7 })).await;
    assert_eq!(result["result"], 7, "the new handler answers: {result:#?}");

    shutdown(&iii).await;
}
