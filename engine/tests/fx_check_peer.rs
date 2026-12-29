// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The `peer` fixture of `fx::check` on the engine of this build. With no VM: the engine of the
//! peer beside the one of the check, and what the worker under test can do on it. Ignored: a full
//! check of a worker with a peer, which boots two microVMs.
//!
//! - `III_FX_SANDBOX_ADAPTER`: a `sandbox-libkrun` with `network.policy`.
//! - `III_FX_E2E_HOME`: the HOME of the adapter, with its images (default: the user's).
//!
//! `cargo test -p iii --test fx_check_peer -- --ignored --nocapture --test-threads 1`
#![cfg(unix)]

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use iii_compose::fx::call_faults::relay::Relay;
use iii_compose::fx::call_faults::{CallError, CallFail, CallWait};
use iii_compose::fx::error::FxError;
use iii_compose::fx::json::Obj;
use iii_compose::fx::live::{SANDBOX_HOME_ENV, Settings};
use iii_compose::fx::mocks::{Destination, FunctionMocks};
use iii_compose::fx::peer::server;
use iii_compose::fx::refusals::RefusedAction;
use iii_compose::fx::report::Progress;
use iii_compose::fx::stack::{CLIENT_NAME, CallsReader, Options, Stack, set_mocks};
use iii_compose::fx::{CheckRequest, LiveBench, Place, check_request};
use iii_sdk::{
    CallRequest, IIIClient, InitOptions, RegisterFunction, WorkerIdentityMode, register_worker,
};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);

/// The user's HOME, before the first test moved it.
static USER_HOME: OnceLock<Option<PathBuf>> = OnceLock::new();

/// As in `fx_check_stack.rs`.
fn private_home() -> Option<PathBuf> {
    USER_HOME
        .get_or_init(|| {
            let user = std::env::var_os("HOME").map(PathBuf::from);
            let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fx-check-peer-home");
            std::fs::create_dir_all(&home).expect("a private HOME");
            // SAFETY: no thread of this binary runs a test now (each test is `serial`).
            unsafe { std::env::set_var("HOME", &home) };
            user
        })
        .clone()
}

fn connect(port: u16, name: &str, token: &str) -> IIIClient {
    register_worker(
        &format!("ws://127.0.0.1:{port}"),
        InitOptions {
            headers: Some(HashMap::from([(
                "Authorization".to_string(),
                format!("Bearer {token}"),
            )])),
            metadata: Some(iii_sdk::iii::WorkerMetadata {
                name: name.to_string(),
                ..Default::default()
            }),
            identity: WorkerIdentityMode::Explicit,
            ..Default::default()
        },
    )
}

fn answers(client: &IIIClient, id: &str, with: &'static str) {
    client.register_function(
        id,
        RegisterFunction::new_async(move |_: Value| async move {
            Ok::<_, iii_sdk::Error>(json!({ "from": with }))
        }),
    );
}

async fn call(client: &IIIClient, id: &str, payload: Value) -> Result<Value, String> {
    let answer = tokio::time::timeout(WAIT, client.call(CallRequest::new(id, payload))).await;
    answer
        .map_err(|_| "no answer".to_string())?
        .map_err(|error| error.to_string())
}

/// `orders` under test, and `orders-peer` with the same functions on the engine of the peer.
struct Two {
    main: Stack,
    peer: Stack,
    /// The connections of the worker under test: to each engine, with one token.
    here: IIIClient,
    there: IIIClient,
    of_peer: IIIClient,
    main_calls: CallsReader,
    peer_calls: CallsReader,
    tokens: [String; 2],
}

async fn two(root: &Path) -> Two {
    let mut options = Options::with_binary(env!("CARGO_BIN_EXE_iii"));
    options.temp_root = root.to_path_buf();
    options.engine_references = BTreeSet::from(["HOME".to_string()]);
    let main = Stack::start(&options).await.expect("the engine");
    let peer = main.beside().await.expect("the engine of the peer");
    assert_ne!(main.dir(), peer.dir());

    // As `Peers` does: the entry of the peer has the name of the worker.
    let own = peer.arm("orders-peer", "orders", vec![]).await;
    let own = own.expect("the peer");
    let token = main.arm("orders", "orders", vec![]).await.expect("armed");
    let admitted = peer.admit("orders", "none", vec![], Arc::clone(&token));
    admitted.await.expect("the worker under test");

    let of_peer = connect(peer.guest_port(), "orders-peer", own.text());
    answers(&of_peer, "orders::get", "the peer");
    let here = connect(main.guest_port(), "orders", token.text());
    answers(&here, "orders::get", "the worker under test");
    let there = connect(peer.guest_port(), "orders", token.text());

    let (mut main_calls, mut peer_calls) = (CallsReader::new(), CallsReader::new());
    for (stack, reader, name) in [
        (&main, &mut main_calls, "orders"),
        (&peer, &mut peer_calls, "orders-peer"),
    ] {
        let up = reader.wait_up(stack.client(), name, WAIT, |record| {
            !record.functions_of(name).is_empty()
        });
        up.await.unwrap_or_else(|error| panic!("{name}: {error}"));
    }
    let tokens = [token.text().to_string(), own.text().to_string()];
    Two {
        main,
        peer,
        here,
        there,
        of_peer,
        main_calls,
        peer_calls,
        tokens,
    }
}

/// Runs `test` on a runtime of its own, with a private HOME.
fn on_two<F: Future<Output = Two>>(test: impl FnOnce(Two) -> F) {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    runtime.block_on(async {
        let two = test(two(root.path()).await).await;
        for client in [two.here, two.there, two.of_peer] {
            client.shutdown_async().await;
        }
        two.peer.close().await;
        two.main.close().await;
    });
}

/// The two have the same ids. Each engine has its own, and the record that the grades read has no
/// call, function or refusal of the other engine.
#[test]
#[serial_test::serial(fx_check_peer)]
fn the_record_of_the_check_has_nothing_of_the_engine_of_the_peer() {
    on_two(|mut two| async move {
        let from_there = call(&two.there, "orders::get", json!({})).await;
        assert_eq!(from_there.expect("the peer")["from"], "the peer");
        let from_here = two.main.call("orders::get", json!({}), WAIT).await;
        assert_eq!(from_here.expect("its own")["from"], "the worker under test");

        // The peer observes the worker under test through its engine, as a bridge does.
        answers(&two.there, "orders-bridge::event", "the worker under test");
        let observer = two.of_peer.observe("orders::get", "orders-bridge::event");
        let ready = tokio::time::timeout(WAIT, observer.ready()).await;
        ready.expect("in time").expect("the observer");
        let again = call(&two.there, "orders::get", json!({})).await;
        again.expect("a call with an event");

        // What would be an ERROR or a lower grade of the worker under test.
        answers(&two.of_peer, "orders::extra", "the peer");
        let refused = call(&two.of_peer, "engine::calls::set", json!({ "mocks": [] })).await;
        assert!(refused.expect_err("refused").contains("FORBIDDEN"));
        call(&two.of_peer, "nobody::here", json!({}))
            .await
            .expect_err("nobody has it");
        tokio::time::sleep(Duration::from_millis(300)).await;

        let calls = two.main_calls.read(two.main.client()).await;
        let calls: Vec<String> = calls
            .expect("the record")
            .into_iter()
            .map(|call| format!("{} -> {}", call.caller.worker, call.function_id))
            .collect();
        assert_eq!(calls, [format!("{CLIENT_NAME} -> orders::get")]);
        let refusals = two.main_calls.refusals();
        assert!(refusals.refused.is_empty(), "{refusals:?}");
        assert!(refusals.strangers.is_empty(), "{refusals:?}");
        assert!(two.main_calls.functions_of("orders-peer").is_empty());

        // The peer's own record has them: the test did what it says.
        let theirs = two.peer_calls.read(two.peer.client()).await;
        let theirs: BTreeSet<String> = theirs
            .expect("the record")
            .into_iter()
            .map(|call| call.function_id)
            .collect();
        for id in ["orders::get", "orders-bridge::event", "nobody::here"] {
            assert!(theirs.contains(id), "{id}: {theirs:?}");
        }
        let refusals = two.peer_calls.refusals();
        assert!(!refusals.refused.is_empty(), "{refusals:?}");
        let functions = two.peer_calls.functions_of("orders-peer");
        assert!(functions.contains("orders::extra"), "{functions:?}");
        two
    });
}

/// The engine of the peer opens no more than the one of the check: it is no way around it.
#[test]
#[serial_test::serial(fx_check_peer)]
fn the_engine_of_the_peer_opens_no_more_than_the_engine_of_the_check() {
    on_two(|mut two| async move {
        for (id, payload) in [
            ("engine::calls::set", json!({ "mocks": [] })),
            ("engine::calls::events", json!({})),
            ("engine::fx::seal::arm", json!({})),
            ("sandbox::create", json!({ "image": "node" })),
            ("compose::up", json!({})),
            ("configuration::get", json!({ "id": "stock" })),
        ] {
            for (which, client) in [("the check", &two.here), ("the peer", &two.there)] {
                let answer = call(client, id, payload.clone()).await;
                let error = answer.expect_err(id);
                assert!(error.contains("FORBIDDEN"), "{id} on {which}: {error}");
            }
        }
        // The entry of the peer.
        let mine = json!({ "id": "orders", "value": { "adapter": "mine" } });
        let answer = call(&two.there, "configuration::set", mine).await;
        let error = answer.expect_err("refused");
        assert!(error.contains("FORBIDDEN"), "{error}");
        two.peer_calls
            .read(two.peer.client())
            .await
            .expect("the record");
        let refused = &two.peer_calls.refusals().refused;
        assert!(refused.iter().all(|refused| {
            refused.worker.as_deref() == Some("orders") && refused.action == RefusedAction::Call
        }));
        assert_eq!(refused.len(), 7, "{refused:?}");
        two
    });
}

/// A mock on the engine of the peer answers the worker under test there, in place of the peer. The
/// engine of the check does not have it.
#[test]
#[serial_test::serial(fx_check_peer)]
fn a_mock_on_the_engine_of_the_peer_answers_there_only() {
    on_two(|mut two| async move {
        let mock = json!([
            { "type": "function", "function": "orders::get",
              "request": { "payload": { "id": "bad" } }, "response": { "result": { "from": 5 } } },
            { "type": "function", "function": "orders::get", "request": { "payload": { "id": "old" } },
              "response": { "error": { "code": "function_not_found", "message": "an older one" } } }
        ]);
        let mock: Vec<Obj> = serde_json::from_value(mock).expect("a mock");
        let mocks = FunctionMocks::of(&mock);
        set_mocks(two.peer.client(), &mocks).await.expect("set");
        let bad = call(&two.there, "orders::get", json!({ "id": "bad" })).await;
        assert_eq!(bad.expect("the mock"), json!({ "from": 5 }));
        let older = call(&two.there, "orders::get", json!({ "id": "old" })).await;
        let older = older.expect_err("the error of the mock");
        assert!(older.to_string().contains("function_not_found"), "{older}");
        let good = call(&two.there, "orders::get", json!({ "id": "o-1" })).await;
        assert_eq!(good.expect("the peer")["from"], "the peer");
        let here = two.main.call("orders::get", json!({ "id": "bad" }), WAIT);
        let here = here.await.expect("its own");
        assert_eq!(here["from"], "the worker under test");

        let calls = two.peer_calls.read(two.peer.client()).await;
        let mocked: Vec<Option<usize>> =
            calls.expect("the record").iter().map(|c| c.mock).collect();
        assert_eq!(mocked, [Some(0), Some(1), None]);
        two
    });
}

/// The worker under test dials the peer through a relay, and has its rights there. One call waits
/// and the next one fails: the engine of the peer gets the first one, when the check lets it go. The
/// function with this id on the engine of the check answers all the time.
#[test]
#[serial_test::serial(fx_check_peer)]
fn a_call_to_the_engine_of_the_peer_waits_and_fails() {
    on_two(|mut two| async move {
        const GET: &str = "orders::get";
        let at = Destination {
            host: "main".into(),
            port: 49134,
        };
        let relay = Relay::start(two.main.guest_port()).await.expect("a relay");
        let beside = relay.beside(two.peer.guest_port(), at.clone()).await;
        let beside = beside.expect("the relay of the peer");
        two.here.shutdown_async().await;
        two.there.shutdown_async().await;
        two.here = connect(relay.port, "orders", &two.tokens[0]);
        answers(&two.here, GET, "the worker under test");
        two.there = connect(beside.port, "orders", &two.tokens[0]);
        let first = call(&two.there, GET, json!({})).await;
        assert_eq!(first.expect("the peer")["from"], "the peer");
        let mut calls = Vec::new();
        let quiet = server::quiet(
            &mut two.peer_calls,
            &two.peer,
            &mut calls,
            server::QUIET_LIMIT,
        )
        .await;
        assert!(quiet.expect("the record"));

        relay.open(&[CallFail {
            function: GET.into(),
            peer: Some(at.clone()),
            error: CallError::Answer {
                code: "DENIED".into(),
                message: "no".into(),
            },
            after: 1,
            times: Some(1),
        }]);
        relay.hold(&[CallWait {
            function: GET.into(),
            peer: Some(at.clone()),
            after: 0,
            steps: Vec::new(),
        }]);
        let there = two.there.clone();
        let waits = tokio::spawn(async move { call(&there, GET, json!({})).await });
        let held = tokio::time::timeout(WAIT, relay.waiting()).await;
        let held = held.expect("a call that waits");
        let here = two.main.call(GET, json!({}), WAIT).await;
        assert_eq!(here.expect("its own")["from"], "the worker under test");
        calls.clear();
        let quiet = server::quiet(
            &mut two.peer_calls,
            &two.peer,
            &mut calls,
            server::QUIET_LIMIT,
        )
        .await;
        assert!(quiet.expect("the record"));
        assert!(
            calls.iter().all(|call| call.function_id != GET),
            "{calls:?}"
        );
        assert!(!waits.is_finished());

        relay.go(&held);
        let waited = waits.await.expect("the call").expect("the peer");
        assert_eq!(waited["from"], "the peer");
        let next = call(&two.there, GET, json!({})).await;
        let next = next.expect_err("it fails");
        assert!(next.contains("DENIED"), "{next}");
        let quiet = server::quiet(
            &mut two.peer_calls,
            &two.peer,
            &mut calls,
            server::QUIET_LIMIT,
        )
        .await;
        assert!(quiet.expect("the record"));
        let calls = calls.iter().filter(|call| call.function_id == GET);
        assert_eq!(
            calls.count(),
            1,
            "the engine of the peer has the first one only"
        );
        let taken = relay.close();
        assert_eq!((taken.waited.len(), taken.happened.len()), (1, 1));
        let stopped: Vec<_> = taken.stopped.iter().map(|call| call.peer.clone()).collect();
        assert_eq!(stopped, [Some(at)]);
        relay.readable().expect("each message");
        two
    });
}

/// What the worker under test does on the engine of the peer is a use of it, on any connection. A
/// call that the peer makes to it is not.
#[test]
#[serial_test::serial(fx_check_peer)]
fn the_record_of_the_peer_says_who_used_the_other_one() {
    on_two(|mut two| async move {
        let mut last = two.peer_calls.traffic("orders");
        let mut since = async |two: &mut Two| {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let read = two.peer_calls.read(two.peer.client()).await;
            read.expect("the record");
            let now = two.peer_calls.traffic("orders");
            let known = std::mem::replace(&mut last, now);
            (now.sent - known.sent, now.got - known.got)
        };
        assert_eq!(since(&mut two).await, (0, 0));
        let answer = call(&two.there, "orders::get", json!({})).await;
        answer.expect("the peer");
        assert!(matches!(since(&mut two).await, (1.., 0)));
        // Also a call that the engine refuses, and a function that it registers.
        let refused = call(&two.there, "engine::calls::set", json!({})).await;
        refused.expect_err("refused");
        assert!(matches!(since(&mut two).await, (1.., 0)));
        answers(&two.there, "orders-bridge::event", "the worker under test");
        assert!(matches!(since(&mut two).await, (1.., 0)));
        // An event of the peer, and the answer to it.
        let event = call(&two.of_peer, "orders-bridge::event", json!({})).await;
        event.expect("the worker under test");
        assert_eq!(since(&mut two).await, (0, 2));
        // What the peer does alone.
        let alone = call(&two.of_peer, "nobody::here", json!({})).await;
        alone.expect_err("nobody has it");
        assert_eq!(since(&mut two).await, (0, 0));
        two
    });
}

/// Each other act on an open connection is a use too: a call of an own function that the peer
/// observes, a function id that the peer has, the end of a function or of an observer, and the end
/// of the connection. What the SDK does alone is none.
#[test]
#[serial_test::serial(fx_check_peer)]
fn each_act_on_an_open_connection_is_a_use_of_the_peer() {
    on_two(|mut two| async move {
        let mut last = two.peer_calls.traffic("orders");
        let mut since = async |two: &mut Two| {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let read = two.peer_calls.read(two.peer.client()).await;
            read.expect("the record");
            let now = two.peer_calls.traffic("orders");
            let known = std::mem::replace(&mut last, now);
            (now.sent - known.sent, now.got - known.got)
        };
        since(&mut two).await;
        let event = two.there.register_function(
            "orders-bridge::changed",
            RegisterFunction::new_async(|_: Value| async { Ok::<_, iii_sdk::Error>(json!({})) }),
        );
        answers(&two.of_peer, "orders::on-remote-change", "the peer");
        assert!(matches!(since(&mut two).await, (1.., 0)));

        // The peer makes an observer: the SDK of the worker answers, and the worker did nothing.
        let watch = two
            .of_peer
            .observe("orders-bridge::changed", "orders::on-remote-change");
        let ready = tokio::time::timeout(WAIT, watch.ready()).await;
        ready.expect("in time").expect("the observer");
        assert!(matches!(since(&mut two).await, (0, _)));
        let own = call(&two.there, "orders-bridge::changed", json!({ "id": 1 })).await;
        own.expect("its own function");
        assert!(matches!(since(&mut two).await, (1.., _)));

        // The peer has this id.
        answers(&two.there, "orders::get", "the worker under test");
        assert!(matches!(since(&mut two).await, (1.., 0)));

        let mine = two.there.observe("orders::get", "orders-bridge::changed");
        let ready = tokio::time::timeout(WAIT, mine.ready()).await;
        ready.expect("in time").expect("the observer");
        assert!(matches!(since(&mut two).await, (1.., 0)));
        mine.dispose().await.expect("the end of the observer");
        assert!(matches!(since(&mut two).await, (1.., 0)));
        event.unregister();
        assert!(matches!(since(&mut two).await, (1.., 0)));

        // Pings, and the counts of the local calls.
        tokio::time::sleep(Duration::from_secs(12)).await;
        assert_eq!(since(&mut two).await, (0, 0));

        two.there.shutdown_async().await;
        assert!(matches!(since(&mut two).await, (1.., 0)));
        two
    });
}

/// A step ends when the peer has nothing more to say, or after a limit: what it sends then can be
/// of another case.
#[test]
#[serial_test::serial(fx_check_peer)]
fn a_step_waits_until_the_peer_is_quiet() {
    on_two(|mut two| async move {
        answers(&two.there, "orders-bridge::event", "the worker under test");
        let began = Instant::now();
        let quiet = server::quiet(
            &mut two.peer_calls,
            &two.peer,
            &mut Vec::new(),
            server::QUIET_LIMIT,
        )
        .await;
        assert!(quiet.expect("the record"));
        assert!(began.elapsed() >= Duration::from_millis(500));

        // An event after each 300 ms, for 2 s: the step has all of them.
        let peer = two.of_peer.clone();
        let events = |count: usize| {
            let peer = peer.clone();
            tokio::spawn(async move {
                for _ in 0..count {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let _ = call(&peer, "orders-bridge::event", json!({})).await;
                }
            })
        };
        let sent = events(6);
        let quiet = server::quiet(
            &mut two.peer_calls,
            &two.peer,
            &mut Vec::new(),
            server::QUIET_LIMIT,
        )
        .await;
        assert!(quiet.expect("the record"));
        assert!(sent.is_finished(), "an event came after the step");

        // No end.
        let began = Instant::now();
        let sent = events(100);
        let limit = Duration::from_secs(3);
        let quiet = server::quiet(&mut two.peer_calls, &two.peer, &mut Vec::new(), limit).await;
        assert!(!quiet.expect("the record"));
        assert!(began.elapsed() >= limit);
        sent.abort();
        two
    });
}

/// The status of a WebSocket handshake with this token.
async fn handshake(port: u16, token: &str) -> u16 {
    let answer = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/"))
        .bearer_auth(token)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send();
    answer.await.expect("an answer").status().as_u16()
}

/// A token opens the engine of its worker, on the listener of the workers. The one of the worker
/// under test opens two, and no listener of a check.
#[test]
#[serial_test::serial(fx_check_peer)]
fn each_token_opens_only_the_listeners_of_its_worker() {
    on_two(|two| async move {
        let [worker, peer] = &two.tokens;
        for (what, port, token, open) in [
            (
                "the worker, its engine",
                two.main.guest_port(),
                worker,
                true,
            ),
            ("the worker, the peer", two.peer.guest_port(), worker, true),
            ("the peer, its engine", two.peer.guest_port(), peer, true),
            ("the peer, the check", two.main.guest_port(), peer, false),
            (
                "the worker, the check's own",
                two.main.port(),
                worker,
                false,
            ),
            ("the worker, the peer's own", two.peer.port(), worker, false),
            ("the peer, its engine's own", two.peer.port(), peer, false),
        ] {
            let status = handshake(port, token).await;
            assert_eq!(status == 101, open, "{what}: {status}");
        }
        two
    });
}

/// `config` of a fixture has no reference, and the engine of a peer expands none: the one of the
/// check has those of the compose file.
#[test]
#[serial_test::serial(fx_check_peer)]
fn the_engine_of_the_peer_expands_no_reference() {
    on_two(|two| async move {
        let entry = json!({ "id": "orders", "value": { "home": "${HOME}" }, "flush": false });
        let set = two.peer.call("configuration::set", entry, WAIT).await;
        set.expect("set");
        let got = call(
            &two.of_peer,
            "configuration::get",
            json!({ "id": "orders" }),
        )
        .await;
        let error = got.expect_err("refused");
        let home = std::env::var("HOME").expect("HOME");
        assert!(error.contains("FORBIDDEN"), "{error}");
        assert!(!error.contains(&home), "{error}");
        two
    });
}

/// A copy of the worker `mirror` in `root`: the check writes interface.json.
fn mirror(root: &Path) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../crates/iii-compose/tests/fx/peer-e2e/mirror");
    let folder = root.join("mirror");
    for part in ["", "src"] {
        std::fs::create_dir_all(folder.join(part)).expect("mkdir");
        for entry in std::fs::read_dir(source.join(part)).expect("the worker") {
            let from = entry.expect("an entry").path();
            if from.is_file() {
                let to = from.file_name().expect("a name");
                std::fs::copy(&from, folder.join(part).join(to)).expect("a copy");
            }
        }
    }
    folder
}

fn check(folder: PathBuf) -> Result<Value, FxError> {
    let home = private_home();
    let home = std::env::var_os("III_FX_E2E_HOME")
        .map(PathBuf::from)
        .or(home);
    if let Some(home) = home {
        // SAFETY: no thread of this binary runs a test now (each test is `serial`).
        unsafe { std::env::set_var(SANDBOX_HOME_ENV, home) };
    }
    iii_compose::set_host_version(env!("CARGO_PKG_VERSION"));
    let place = Place {
        compose: None,
        working: folder,
    };
    let bench = LiveBench(Settings {
        iii: Some(env!("CARGO_BIN_EXE_iii").into()),
    });
    let request = CheckRequest {
        path: ".".into(),
        ..CheckRequest::default()
    };
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let began = Instant::now();
    let progress = Progress::default();
    let checked = runtime.block_on(check_request(&request, &place, &bench, &progress));
    eprintln!("the check took {} ms", began.elapsed().as_millis());
    checked.map(|checked| serde_json::to_value(&checked).expect("JSON"))
}

/// The grade of each function of a check.
fn grades(checked: &Value) -> Vec<(&str, &str)> {
    fn text<'a>(function: &'a Value, key: &str) -> &'a str {
        function[key].as_str().expect("a text")
    }
    let functions = checked["functions"].as_array().expect("functions");
    let grade = functions.iter().map(|f| (text(f, "id"), text(f, "grade")));
    grade.collect()
}

/// The peer runs the last line of `mirror::get`, and no case does. All its other lines ran, and the
/// check saw its one effect: with the lines of the peer in the coverage it would be `confirmed`, as
/// [`a_case_that_runs_the_line_of_the_peer_confirms_the_function`] shows.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
#[serial_test::serial(fx_check_peer)]
fn the_peer_of_mirror_counts_for_nothing() {
    let root = tempfile::tempdir().expect("a temp root");
    let folder = mirror(root.path());
    let source = std::fs::read_to_string(folder.join("src/worker.ts")).expect("the source");
    let checked = check(folder);
    let checked = checked.unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    eprintln!("{checked:#}");
    let expected = [
        ("mirror::get", "declared"),
        // Its calls to the peer wait and fail.
        ("mirror::read", "confirmed"),
        ("mirror::change", "confirmed"),
        ("mirror::ask", "confirmed"),
        ("mirror::word", "confirmed"),
        ("mirror::silent", "unknown"),
        // The type of the function that a `call` calls in its case explains no use of the peer.
        ("mirror::beside", "unknown"),
        ("mirror::later", "unknown"),
        // It has no type for the peer, and the use of `silent` can be late work of it.
        ("mirror::after", "declared"),
    ];
    assert_eq!(grades(&checked), expected, "{checked:#}");
    let mut lines = source.lines();
    let line = 1 + lines
        .position(|line| line.contains("return { store: 'here' }"))
        .expect("the line of the store");
    let get = &checked["functions"][0];
    assert_eq!(
        get["not_reached"],
        json!({ "src/worker.ts": line.to_string() })
    );
    assert_eq!(get["not_seen"], json!([]));

    // The event is of the case that made it. `silent` uses the connection that the start opened.
    let late =
        "mirror::later: write of the file /work/event-b.txt: seen, no type on a line that ran";
    let silent = "mirror::silent: tcp main:49134: seen, no type on a line that ran";
    let beside = "mirror::beside: tcp main:49134: seen, no type on a line that ran";
    assert_eq!(checked["errors"], json!([silent, beside, late]));

    // The file that it writes, its calls, its functions, its name.
    let interface = std::fs::read_to_string(root.path().join("mirror/interface.json"));
    let interface = interface.expect("interface.json");
    let warnings = checked["warnings"].to_string();
    for of_peer in [
        "/work/only-the-peer",
        "nobody::here",
        "engine::calls",
        "store::",
        "mirror-peer",
    ] {
        assert!(!interface.contains(of_peer), "{of_peer}: {interface}");
        assert!(!warnings.contains(of_peer), "{of_peer}: {warnings}");
    }
}

/// The control of the test above: the same function, with its last line run by a case.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
#[serial_test::serial(fx_check_peer)]
fn a_case_that_runs_the_line_of_the_peer_confirms_the_function() {
    let root = tempfile::tempdir().expect("a temp root");
    let folder = mirror(root.path());
    let path = folder.join("cases.json");
    let text = std::fs::read_to_string(&path).expect("the cases");
    let mut cases: Value = serde_json::from_str(&text).expect("JSON");
    let here = json!({ "function": "mirror::get", "name": "here", "payload": { "here": true } });
    let list = cases["cases"].as_array_mut().expect("the cases");
    list.push(here);
    // Their ERROR lowers each function with no type for the peer.
    let silent = [json!("mirror::silent"), json!("mirror::beside")];
    list.retain(|case| !silent.contains(&case["function"]));
    std::fs::write(&path, cases.to_string()).expect("write");
    let checked = check(folder);
    let checked = checked.unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    let grades = grades(&checked);
    for function in [
        "mirror::get",
        "mirror::read",
        "mirror::ask",
        "mirror::word",
        "mirror::after",
    ] {
        assert!(grades.contains(&(function, "confirmed")), "{checked:#}");
    }
}

/// The peer stops at its start: the error names the fixture and has the log of the peer.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
#[serial_test::serial(fx_check_peer)]
fn a_peer_that_does_not_come_up_is_a_clear_error() {
    let root = tempfile::tempdir().expect("a temp root");
    let folder = mirror(root.path());
    let source = folder.join("src/worker.ts");
    let text = std::fs::read_to_string(&source).expect("the source");
    let stop = "if (process.env.STORE) throw new Error('no disk for the store')\nconst iii =";
    std::fs::write(&source, text.replacen("const iii =", stop, 1)).expect("write");
    let error = check(folder).expect_err("no peer");
    eprintln!("{error}");
    assert_eq!(error.code(), "FX_WORKER_NOT_UP");
    let error = error.to_string();
    assert!(error.contains("the `peer` fixture main:49134"), "{error}");
    assert!(error.contains("no disk for the store"), "{error}");
}
