//! `idle_timeout_ms` and `worker_name_conflict: wait` end to end: a session
//! that stops answering is dropped, and a replacement started while the
//! current owner of its worker name is still connected takes the name, and
//! the registrations it queued, once that owner's session ends.

mod observe_support;

use futures_util::{SinkExt, StreamExt};
use observe_support::{Client, Setup, TestEngine, connect, eventually, registered, spawn};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Leaves a healthy client's pong well over a second.
const IDLE_TIMEOUT_MS: u64 = 2_000;

async fn engine() -> TestEngine {
    spawn(Setup {
        worker_manager: Some(
            json!({ "worker_name_conflict": "wait", "idle_timeout_ms": IDLE_TIMEOUT_MS }),
        ),
        ..Setup::default()
    })
    .await
}

/// Polls `f` for up to `secs` seconds.
async fn within(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while tokio::time::Instant::now() < deadline {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    f()
}

fn named(t: &TestEngine, name: &str) -> bool {
    t.engine.worker_registry.workers.iter().any(|worker| {
        t.engine
            .worker_registry
            .get_worker_name(worker.key())
            .as_deref()
            == Some(name)
    })
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
struct Unread {
    sink: futures_util::stream::SplitSink<Ws, WsMessage>,
    _stream: futures_util::stream::SplitStream<Ws>,
    worker_id: uuid::Uuid,
    reattach_token: String,
}

/// A raw connection that registers `name` and `functions`, then reads
/// nothing past `WorkerRegistered`: the stream half stays unpolled for as
/// long as the peer lives.
async fn unread_worker(t: &TestEngine, name: &str, functions: &[&str]) -> Unread {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}/", t.port))
        .await
        .unwrap();
    let (mut sink, mut unread) = ws.split();
    let welcome: Value = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match unread.next().await {
                Some(Ok(WsMessage::Text(text))) => break serde_json::from_str(&text).unwrap(),
                Some(Ok(_)) => {}
                other => panic!("the socket ended before WorkerRegistered: {other:?}"),
            }
        }
    })
    .await
    .expect("WorkerRegistered within 5 s");
    let mut frames = vec![
        json!({ "type": "invokefunction", "function_id": "engine::workers::register",
        "data": { "runtime": "test", "version": "0.27.0", "name": name },
        "action": { "type": "void" } }),
    ];
    frames.extend(
        functions
            .iter()
            .map(|id| json!({ "type": "registerfunction", "id": id })),
    );
    for frame in frames {
        sink.send(WsMessage::Text(frame.to_string().into()))
            .await
            .unwrap();
    }
    for id in functions {
        registered(&t.engine, "default", id).await;
    }
    Unread {
        sink,
        _stream: unread,
        worker_id: welcome["worker_id"].as_str().unwrap().parse().unwrap(),
        reattach_token: welcome["reattach_token"].as_str().unwrap().to_string(),
    }
}

/// Floods `function_id`, hosted by a peer that does not read, until its queue
/// is full; the calls go in the background.
async fn fill_queue(
    t: &TestEngine,
    mut caller: Client,
    peer: uuid::Uuid,
    function_id: &'static str,
) -> tokio::task::JoinHandle<(Client, Vec<uuid::Uuid>)> {
    let blob = "x".repeat(256 * 1024);
    let flood = tokio::spawn(async move {
        let mut calls = Vec::new();
        for _ in 0..240 {
            calls.push(caller.call(function_id, json!({ "blob": blob })).await);
        }
        (caller, calls)
    });
    let peer = t.engine.worker_registry.get_worker(&peer).unwrap();
    assert!(
        within(20, || peer.channel.capacity() == 0).await,
        "the peer's queue fills"
    );
    flood
}

/// Keeps sending pings (and nothing else) from a peer that does not read:
/// with its queue full, its read loop waits to queue the pong.
fn keep_pinging(
    mut sink: futures_util::stream::SplitSink<Ws, WsMessage>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while sink.send(WsMessage::Ping(Default::default())).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
}

fn name_of(t: &TestEngine, worker: &Client) -> Option<String> {
    t.engine.worker_registry.get_worker_name(&worker.worker_id)
}

fn rejected(frame: &serde_json::Value) -> bool {
    frame["type"] == "registrationrejected"
}

/// The owner freezes (registers, then never reads or writes again). Its
/// session is dropped at the deadline: the call in flight to it fails, and
/// the waiting replacement takes the name and its queued function.
#[tokio::test]
async fn a_frozen_owner_is_dropped_and_the_waiter_takes_its_name_and_functions() {
    let t = engine().await;
    let mut caller = connect(&t, "caller", true).await;

    let _frozen = unread_worker(&t, "svc", &["svc::run"]).await;
    let in_flight = caller.call("svc::run", json!({ "n": 1 })).await;

    let mut waiter = Client::connect_with(t.port, "svc", true, None).await;
    waiter.register_function("svc::run").await;

    let failed = caller.result(in_flight).await;
    assert!(
        !failed["error"].is_null(),
        "the call in flight to the dropped owner fails: {failed}"
    );
    assert!(
        eventually(|| name_of(&t, &waiter).as_deref() == Some("svc")).await,
        "the waiter takes the name"
    );
    assert!(!waiter.has_seen(rejected));
    // The name is granted before the queued registrations are replayed.
    registered(&t.engine, "default", "svc::run").await;

    let call = caller.call("svc::run", json!({ "n": 2 })).await;
    let invoke = waiter.invoked("svc::run").await;
    waiter.reply(&invoke, json!({ "by": "waiter" })).await;
    assert_eq!(caller.result(call).await["result"]["by"], "waiter");
}

/// A replacement that waits for its name cannot write an entry that lists it
/// yet. It is told to retry, and the same call succeeds once it has the name.
#[tokio::test]
async fn a_waiter_can_retry_a_configuration_write_once_it_has_its_name() {
    use iii::workers::{
        configuration::{ConfigurationWorker, adapters::fs::FsAdapter},
        traits::Worker,
    };

    let t = engine().await;
    let dir = tempfile::tempdir().unwrap();
    let adapter = FsAdapter::new(Some(json!({ "directory": dir.path() })))
        .await
        .unwrap();
    let configuration = ConfigurationWorker::for_test(t.engine.clone(), Arc::new(adapter));
    configuration.register_functions(t.engine.clone());

    let mut owner = connect(&t, "billing", true).await;
    let created = owner
        .call(
            "configuration::register",
            json!({
                "id": "billing",
                "name": "Billing",
                "description": "test",
                "schema": { "type": "object" },
                "initial_value": { "n": 1 },
                "writers": ["self"],
            }),
        )
        .await;
    assert!(owner.result(created).await["error"].is_null());

    let mut waiter = Client::connect(t.port, "billing", true).await;
    let write = json!({ "id": "billing", "value": { "n": 2 } });
    let early = waiter.call("configuration::set", write.clone()).await;
    assert_eq!(
        waiter.result(early).await["error"]["code"],
        "REGISTRATION_PENDING"
    );

    owner.disconnect().await;
    assert!(eventually(|| name_of(&t, &waiter).as_deref() == Some("billing")).await);
    let retried = waiter.call("configuration::set", write).await;
    assert!(waiter.result(retried).await["error"].is_null());
}

/// The owner reconnects (a network blip) while a replacement waits: its
/// `Reattach` keeps the name for it, and the replacement keeps waiting.
#[tokio::test]
async fn a_reattaching_owner_keeps_its_name_from_a_waiter() {
    let t = engine().await;
    let owner = connect(&t, "svc", true).await;
    let mut waiter = Client::connect_with(t.port, "svc", true, None).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiter.has_seen(rejected), "the replacement waits");

    let identity = (owner.worker_id, owner.reattach_token.clone());
    let mut back = Client::connect_with(t.port, "svc", true, Some(identity)).await;
    assert!(
        eventually(|| name_of(&t, &back).as_deref() == Some("svc")).await,
        "the returning owner keeps its name"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!back.has_seen(rejected));
    assert!(!waiter.has_seen(rejected));
    assert_eq!(name_of(&t, &waiter), None, "the replacement still waits");
    drop(owner);
}

/// The owner reconnects under another worker name: the name its `Reattach`
/// held for it is let go once it registers, and the waiter takes it.
#[tokio::test]
async fn a_reattach_that_registers_another_name_lets_the_waiter_in() {
    let t = engine().await;
    let owner = connect(&t, "svc", true).await;
    let waiter = Client::connect_with(t.port, "svc", true, None).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let identity = (owner.worker_id, owner.reattach_token.clone());
    let back = Client::connect_with(t.port, "svc-renamed", true, Some(identity)).await;
    assert!(
        eventually(|| name_of(&t, &back).as_deref() == Some("svc-renamed")).await,
        "the returning owner registers its new name"
    );
    assert!(
        eventually(|| name_of(&t, &waiter).as_deref() == Some("svc")).await,
        "the waiter takes the name the owner left"
    );
    drop(owner);
}

/// The owner reconnects twice before it registers (its first `Reattach` still
/// waits for the stuck connection it retires): the name moves on to the
/// second reconnect, not to the waiter. The second registers only once the
/// first is gone, so a name the first let go would reach the waiter first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_reattach_before_the_register_keeps_the_name() {
    let t = spawn(Setup {
        worker_manager: Some(json!({ "worker_name_conflict": "wait", "idle_timeout_ms": 0 })),
        namespace_grace_ms: Some(500),
        ..Setup::default()
    })
    .await;
    let caller = connect(&t, "caller", true).await;
    let old = unread_worker(&t, "svc", &["svc::run"]).await;
    let _flood = fill_queue(&t, caller, old.worker_id, "svc::run").await;
    let _pinger = keep_pinging(old.sink);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let waiter = Client::connect_with(t.port, "svc", true, None).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let first = Client::connect_with(
        t.port,
        "svc",
        true,
        Some((old.worker_id, old.reattach_token.clone())),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let first_id = first.worker_id;
    let token = first.reattach_token.clone();
    drop(first);
    let mut second = Client::open(t.port, "svc").await;
    second
        .send(json!({
            "type": "reattach",
            "previous_worker_id": first_id.to_string(),
            "reattach_token": token,
        }))
        .await;
    assert!(
        within(15, || t
            .engine
            .worker_registry
            .get_worker(&first_id)
            .is_none())
        .await,
        "the first reconnect is retired"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    second.announce(true).await;
    assert!(
        within(20, || name_of(&t, &second).as_deref() == Some("svc")).await,
        "the second reconnect keeps the name"
    );
    assert!(!second.has_seen(rejected));
    assert_eq!(name_of(&t, &waiter), None, "the waiter still waits");
}

/// The owner comes back under a name another live worker holds: it waits for
/// that one, and lets its old name go before it does.
#[tokio::test]
async fn a_reattach_waiting_for_another_name_lets_its_old_one_go() {
    let t = engine().await;
    let owner = connect(&t, "svc", true).await;
    let _holder = connect(&t, "svc2", true).await;
    let waiter = Client::connect_with(t.port, "svc", true, None).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let identity = (owner.worker_id, owner.reattach_token.clone());
    let back = Client::connect_with(t.port, "svc2", true, Some(identity)).await;
    assert!(
        eventually(|| name_of(&t, &waiter).as_deref() == Some("svc")).await,
        "the waiter takes the name the owner left"
    );
    assert_eq!(name_of(&t, &back), None, "the owner waits for its new name");
    drop(owner);
}

/// A replacement that disconnects while waiting stops waiting: it never takes
/// the name, and the next worker does once the owner leaves.
#[tokio::test]
async fn a_waiter_that_disconnects_stops_waiting() {
    let t = engine().await;
    let owner = connect(&t, "svc", true).await;
    let waiter = Client::connect_with(t.port, "svc", true, None).await;
    let waiter_id = waiter.worker_id;
    tokio::time::sleep(Duration::from_millis(200)).await;
    waiter.disconnect().await;
    assert!(eventually(|| t.engine.worker_registry.get_worker(&waiter_id).is_none()).await);

    owner.disconnect().await;
    let next = connect(&t, "svc", true).await;
    assert_eq!(
        name_of(&t, &next).as_deref(),
        Some("svc"),
        "the next worker takes the name"
    );
}

/// A peer that stops reading while calls keep coming fills its queue, and a
/// ping it sends then leaves its read loop waiting on that queue to answer.
/// The deadline still drops it, and the calls queued to it fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_whose_queue_is_full_is_still_dropped() {
    let t = engine().await;
    let caller = connect(&t, "caller", true).await;
    let stuck = unread_worker(&t, "stuck", &["stuck::sink"]).await;
    let flood = fill_queue(&t, caller, stuck.worker_id, "stuck::sink").await;
    let pinger = keep_pinging(stuck.sink);

    assert!(
        within(IDLE_TIMEOUT_MS / 1000 + 10, || !named(&t, "stuck")).await,
        "a peer that does not read is dropped even with its read loop stuck"
    );
    let (mut caller, calls) = tokio::time::timeout(Duration::from_secs(10), flood)
        .await
        .expect("the caller's sends move once the peer is dropped")
        .unwrap();
    for call in calls {
        let result = caller.result(call).await;
        assert!(
            !result["error"].is_null(),
            "a call to the dropped peer fails: {result}"
        );
    }
    pinger.abort();
}

/// The previous connection's read loop never finishes (stuck on a full queue,
/// with no idle deadline), so its owner's `Reattach` waits the full eviction
/// timeout. The grace timer of the returning connection fires meanwhile: the
/// name the `Reattach` moved stays with it, not with the waiter. In `default`
/// only: the timer fixes the connection to `default`, so an owner of a name
/// in another namespace registers there and lets its old name go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_reattach_in_default_keeps_its_name_past_the_grace_period() {
    let t = spawn(Setup {
        worker_manager: Some(json!({ "worker_name_conflict": "wait", "idle_timeout_ms": 0 })),
        namespace_grace_ms: Some(500),
        ..Setup::default()
    })
    .await;
    let caller = connect(&t, "caller", true).await;
    let old = unread_worker(&t, "svc", &["svc::run"]).await;
    let _flood = fill_queue(&t, caller, old.worker_id, "svc::run").await;
    let _pinger = keep_pinging(old.sink);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let waiter = Client::connect_with(t.port, "svc", true, None).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut back = Client::connect_with(
        t.port,
        "svc",
        true,
        Some((old.worker_id, old.reattach_token.clone())),
    )
    .await;
    assert!(
        within(15, || name_of(&t, &back).as_deref() == Some("svc")).await,
        "the returning owner keeps its name"
    );
    assert!(!back.has_seen(rejected));
    assert_eq!(name_of(&t, &waiter), None, "the waiter still waits");
}

/// With `wait`, a register that arrives after the namespace grace period is
/// refused as with `reject`: what the worker sent before it was already
/// registered.
#[tokio::test]
async fn a_register_later_than_the_grace_period_is_refused() {
    let t = spawn(Setup {
        worker_manager: Some(json!({ "worker_name_conflict": "wait" })),
        namespace_grace_ms: Some(200),
        ..Setup::default()
    })
    .await;
    let _owner = connect(&t, "svc", true).await;
    let mut late = Client::open(t.port, "svc").await;
    late.register_function("svc::other").await;
    registered(&t.engine, "default", "svc::other").await;
    late.announce(true).await;
    late.expect("refused", rejected).await;
}

/// The session's auth may take longer than `idle_timeout_ms`: the clock
/// starts after it, so a client that waits for `WorkerRegistered` before it
/// sends anything is not dropped at once.
#[tokio::test]
async fn a_slow_auth_does_not_count_as_silence() {
    use iii::engine::{EngineTrait, Handler, RegisterFunctionRequest};
    use iii::function::FunctionResult;
    let t = spawn(Setup {
        rbac: Some(json!({ "auth_function_id": "test::slow-auth" })),
        worker_manager: Some(json!({ "idle_timeout_ms": IDLE_TIMEOUT_MS })),
        ..Setup::default()
    })
    .await;
    t.engine.register_function_handler(
        RegisterFunctionRequest {
            function_id: "test::slow-auth".to_string(),
            description: None,
            request_format: None,
            response_format: None,
            metadata: None,
        },
        Handler::new(|_: Value| async {
            tokio::time::sleep(Duration::from_millis(IDLE_TIMEOUT_MS * 3 / 2)).await;
            FunctionResult::Success(Some(json!({})))
        }),
    );

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}/", t.port))
        .await
        .unwrap();
    let mut registered = false;
    let quiet = Duration::from_millis(IDLE_TIMEOUT_MS * 3 / 2 + IDLE_TIMEOUT_MS * 2);
    let _ = tokio::time::timeout(quiet, async {
        while let Some(frame) = ws.next().await {
            match frame.expect("the engine must not drop it") {
                WsMessage::Text(text) if text.contains("workerregistered") => registered = true,
                WsMessage::Close(_) => panic!("dropped right after a slow auth"),
                _ => {}
            }
        }
        panic!("dropped right after a slow auth");
    })
    .await;
    assert!(registered, "it got WorkerRegistered");
}
