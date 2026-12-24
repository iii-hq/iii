// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The op `call` of `fails` on the engine of this build, with no VM: a real worker behind the
//! relay of the check. The relay changes nothing of what the engine knows of the worker, and the
//! record of the check has each thing that the worker does around a restart. Ignored: full checks
//! of a small worker, which boot microVMs.
//!
//! - `III_FX_SANDBOX_ADAPTER`: a `sandbox-libkrun` with `network.policy`.
//! - `III_FX_E2E_HOME`: the HOME of the adapter, with its images (default: the user's).
//!
//! `cargo test -p iii --test fx_check_calls -- --ignored --nocapture --test-threads 1`
#![cfg(unix)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use iii_compose::fx::call_faults::relay::Relay;
use iii_compose::fx::call_faults::settle::{LIMITS, Limits, settle};
use iii_compose::fx::call_faults::{CallError, CallFail, CallWait, Nothing};
use iii_compose::fx::caller::{Observers, SOURCE};
use iii_compose::fx::error::FxError;
use iii_compose::fx::json::Obj;
use iii_compose::fx::live::{SANDBOX_HOME_ENV, Settings};
use iii_compose::fx::mocks::FunctionMocks;
use iii_compose::fx::refusals::{Did, RefusedAction};
use iii_compose::fx::report::Progress;
use iii_compose::fx::run::{CallFrom, Case};
use iii_compose::fx::stack::{
    CallsReader, Host, Options, Proof, RecordedCall, Stack, calls_of, set_mocks,
};
use iii_compose::fx::{CheckRequest, LiveBench, Place, check_request};
use iii_sdk::{
    CallRequest, IIIClient, InitOptions, RegisterFunction, WorkerIdentityMode, register_worker,
};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);
const TARGET: &str = "orders";

/// The user's HOME, before the first test moved it.
static USER_HOME: OnceLock<Option<PathBuf>> = OnceLock::new();

/// As in `fx_check_stack.rs`.
fn private_home() -> Option<PathBuf> {
    USER_HOME
        .get_or_init(|| {
            let user = std::env::var_os("HOME").map(PathBuf::from);
            let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fx-check-calls-home");
            std::fs::create_dir_all(&home).expect("a private HOME");
            // SAFETY: no thread of this binary runs a test now (each test is `serial`).
            unsafe { std::env::set_var("HOME", &home) };
            user
        })
        .clone()
}

fn connect(port: u16, name: &str, token: Option<&str>) -> IIIClient {
    let headers = token.map(|token| ("Authorization".to_string(), format!("Bearer {token}")));
    register_worker(
        &format!("ws://127.0.0.1:{port}"),
        InitOptions {
            headers: Some(HashMap::from_iter(headers)),
            metadata: Some(iii_sdk::iii::WorkerMetadata {
                name: name.to_string(),
                ..Default::default()
            }),
            identity: WorkerIdentityMode::Explicit,
            ..Default::default()
        },
    )
}

fn answers(client: &IIIClient, id: &str) {
    client.register_function(
        id,
        RegisterFunction::new_async(|asked: Value| async move { Ok::<_, iii_sdk::Error>(asked) }),
    );
}

async fn call(client: &IIIClient, id: &str, payload: Value) -> Result<Value, String> {
    let answer = tokio::time::timeout(WAIT, client.call(CallRequest::new(id, payload))).await;
    answer
        .map_err(|_| "no answer".to_string())?
        .map_err(|error| error.to_string())
}

/// A call whose connection ends: the SDK waits for its answer until the time of the call is over.
async fn lost(client: &IIIClient, id: &str) {
    let asked = CallRequest {
        timeout_ms: Some(3_000),
        ..CallRequest::new(id, json!({ "job": 1 }))
    };
    client.call(asked).await.expect_err("the connection ends");
}

/// `orders` is under test, behind the relay. `stock` is another worker of the run.
struct Bench {
    stack: Stack,
    relay: Relay,
    orders: IIIClient,
    stock: IIIClient,
    calls: CallsReader,
    token: String,
}

fn on_bench(test: impl AsyncFnOnce(&mut Bench)) {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    runtime.block_on(async {
        let mut options = Options::with_binary(env!("CARGO_BIN_EXE_iii"));
        options.temp_root = root.path().to_path_buf();
        let stack = Stack::start(&options).await.expect("the engine");
        let relay = Relay::start(stack.guest_port()).await.expect("the relay");
        let token = stack.arm(TARGET, TARGET, vec![]).await.expect("armed");
        let of_stock = stack.arm("stock", "stock", vec![]).await.expect("armed");
        let stock = connect(stack.guest_port(), "stock", Some(of_stock.text()));
        answers(&stock, "stock::take");
        let orders = connect(relay.port, TARGET, Some(token.text()));
        answers(&orders, "orders::get");
        answers(&orders, "orders::event");
        let mut calls = CallsReader::new();
        let up = calls.wait_up(stack.client(), TARGET, WAIT, |record| {
            record.has_all(["orders::get", "orders::event", "stock::take"])
        });
        up.await.expect("up");
        let observer = orders.observe("stock::take", "orders::event");
        let ready = tokio::time::timeout(WAIT, observer.ready()).await;
        ready.expect("in time").expect("the observer");
        calls.read(stack.client()).await.expect("the record");
        calls.during(Some("orders::get"));
        let token = token.text().to_string();
        let mut bench = Bench {
            stack,
            relay,
            orders,
            stock,
            calls,
            token,
        };
        test(&mut bench).await;
        bench.orders.shutdown_async().await;
        bench.stock.shutdown_async().await;
        bench.stack.close().await;
    });
}

fn fails(function: &str, error: CallError, times: Option<u64>) -> CallFail {
    CallFail {
        function: function.into(),
        peer: None,
        error,
        after: 0,
        times,
    }
}

fn restart() -> CallError {
    CallError::Restart {
        restart: Nothing {},
    }
}

/// Limits for a wait that ends with an error.
const SHORT: Limits = Limits {
    restart: Duration::from_secs(6),
    call: Duration::from_millis(500),
    ..LIMITS
};

impl Bench {
    fn open(&mut self, entries: &[CallFail]) {
        self.calls.during(Some("orders::get"));
        self.calls.open_cut(TARGET);
        self.relay.open(entries);
    }

    async fn settle(&mut self, limits: Limits) -> Result<Vec<RecordedCall>, FxError> {
        let client = self.stack.client();
        settle(&self.relay, &mut self.calls, client, TARGET, limits).await
    }

    /// The acts of the step, as `live` reads them.
    fn close(&mut self) -> Vec<(Did, String)> {
        let taken = self.relay.close();
        self.calls.close_cut(taken.restarts);
        let acts = &self.calls.refusals().acts;
        let acts = acts.iter().filter(|act| act.worker == TARGET);
        acts.map(|act| (act.did.clone(), act.function_id.clone()))
            .collect()
    }

    async fn has_worker(&self, name: &str) -> bool {
        let listed = self.stack.call("engine::workers::list", json!({}), WAIT);
        let listed = listed.await.expect("the workers");
        let rows = listed["workers"].as_array().expect("a list");
        rows.iter().any(|row| row["name"] == name)
    }

    /// When the engine started, as `client` sees it, and the row of `orders` with no id and no
    /// time.
    async fn workers(&self, client: &IIIClient) -> (u64, Value) {
        let list = call(client, "engine::workers::list", json!({})).await;
        let list = list.expect("the workers");
        let rows = list["workers"].as_array().expect("rows");
        let of_engine = rows.iter().filter(|row| row["runtime"] == "engine");
        let start = of_engine.filter_map(|row| row["connected_at_ms"].as_u64());
        let row = rows.iter().find(|row| row["name"] == TARGET);
        let mut row = row.expect("orders").clone();
        for key in ["id", "connected_at_ms", "active_invocations"] {
            row[key].take();
        }
        (start.min().expect("a start"), row)
    }
}

/// The engine knows the worker by its token, its name and its address. They are the same ones with
/// no relay, and the token is as necessary as with none.
#[test]
#[serial_test::serial(fx_check_calls)]
fn the_engine_sees_the_same_worker_behind_the_relay() {
    on_bench(async |bench| {
        let (start, behind) = bench.workers(&bench.stock).await;
        assert_eq!(bench.workers(&bench.orders).await, (start, behind.clone()));
        let refusal = |port: u16, token: Option<&'static str>| async move {
            let client = connect(port, TARGET, token);
            let answer = client.call(CallRequest::new("stock::take", json!({})));
            let answer = tokio::time::timeout(Duration::from_secs(3), answer).await;
            client.shutdown_async().await;
            assert!(!matches!(answer, Ok(Ok(_))), "{answer:?}");
        };
        refusal(bench.relay.port, None).await;
        refusal(bench.relay.port, Some("not-a-token")).await;

        // What the engine refuses, it refuses behind the relay, with the name of the worker.
        let refused = call(&bench.orders, "engine::calls::set", json!({ "mocks": [] })).await;
        assert!(refused.expect_err("refused").contains("FORBIDDEN"));
        let taken = call(&bench.orders, "stock::take", json!({ "n": 1 })).await;
        assert_eq!(taken.expect("stock")["n"], 1);
        let calls = bench.calls.read(bench.stack.client()).await;
        let calls = calls.expect("the record");
        let mine = |id: &str| calls.iter().find(|call| call.function_id == id).cloned();
        let of_relay = mine("stock::take").expect("the call");
        assert_eq!(of_relay.caller.worker, TARGET);
        assert_eq!(of_relay.caller.proof, Some(Proof::RunToken));
        assert_eq!(of_relay.host, Some(Host::Worker("stock".into())));
        let refused = &bench.calls.refusals().refused;
        let refused: Vec<_> = refused
            .iter()
            .map(|refused| (refused.action, refused.worker.as_deref()))
            .collect();
        // The connection with no token, and the call.
        let expected = [
            (RefusedAction::Connect, None),
            (RefusedAction::Call, Some(TARGET)),
        ];
        assert_eq!(refused, expected);

        // The same worker with no relay: the same row, and the same line of the record.
        bench.orders.shutdown_async().await;
        // The engine refuses a new connection while it has the old one.
        let gone = async {
            while bench.has_worker(TARGET).await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(WAIT, gone).await.expect("gone");
        let port = bench.stack.guest_port();
        bench.orders = connect(port, TARGET, Some(&bench.token));
        answers(&bench.orders, "orders::get");
        answers(&bench.orders, "orders::event");
        let back = bench
            .calls
            .wait_up(bench.stack.client(), TARGET, WAIT, |record| {
                record.has_all(["orders::get", "orders::event"])
            });
        back.await.expect("back");
        let observer = bench.orders.observe("stock::take", "orders::event");
        let ready = tokio::time::timeout(WAIT, observer.ready()).await;
        ready.expect("in time").expect("the observer");
        let taken = call(&bench.orders, "stock::take", json!({ "n": 1 })).await;
        taken.expect("stock");
        assert_eq!(bench.workers(&bench.stock).await, (start, behind));
        let calls = bench.calls.read(bench.stack.client()).await;
        let direct = calls
            .expect("the record")
            .into_iter()
            .find(|call| call.function_id == "stock::take" && call.caller.worker == TARGET);
        let mut direct = direct.expect("the call");
        assert!(direct.invocation_id.is_some() && direct.invocation_id != of_relay.invocation_id);
        direct.at_ms = of_relay.at_ms;
        direct.invocation_id = of_relay.invocation_id.clone();
        assert_eq!(direct, of_relay);
    });
}

/// A worker behind a restart: it comes back with what it had, which is no act of it. It sees a new
/// start of the engine, and the other worker does not.
#[test]
#[serial_test::serial(fx_check_calls)]
fn a_restart_is_no_act_of_the_worker() {
    on_bench(async |bench| {
        let (start, _) = bench.workers(&bench.orders).await;
        bench.open(&[fails("stock::take", restart(), Some(2))]);
        let orders = bench.orders.clone();
        // A job, after the answer of the case.
        let job = tokio::spawn(async move {
            lost(&orders, "stock::take").await;
            lost(&orders, "stock::take").await;
            call(&orders, "stock::take", json!({ "job": 1 })).await
        });
        let seen = bench.settle(LIMITS).await.expect("back");
        job.await.expect("the job").expect("the third call");
        let well = seen.iter().filter(|call| call.function_id == "stock::take");
        assert_eq!(well.count(), 1, "{seen:?}");
        assert_eq!(bench.calls.functions_of(TARGET).len(), 2);
        assert_eq!(bench.close(), []);

        let (after, _) = bench.workers(&bench.orders).await;
        assert!(after > start, "{after} {start}");
        assert_eq!(bench.workers(&bench.stock).await.0, start);

        // The next step has no restart, and what the worker had is nothing new to it.
        bench.open(&[]);
        bench.settle(LIMITS).await.expect("nothing to wait for");
        assert_eq!(bench.close(), []);
        answers(&bench.orders, "orders::late");
        tokio::time::sleep(Duration::from_millis(300)).await;
        bench.open(&[]);
        bench.settle(LIMITS).await.expect("nothing to wait for");
        assert_eq!(bench.close(), [(Did::Registered, "orders::late".into())]);
    });
}

/// What the worker does more than to come back stays in the record: a new function, a second one
/// of the same id, a new observer, and a function that it does not have again.
#[test]
#[serial_test::serial(fx_check_calls)]
fn a_restart_hides_no_act_of_the_worker() {
    on_bench(async |bench| {
        bench.open(&[fails("stock::take", restart(), Some(1))]);
        lost(&bench.orders, "stock::take").await;
        answers(&bench.orders, "orders::new");
        let observer = bench.orders.observe("stock::take", "orders::get");
        let ready = tokio::time::timeout(WAIT, observer.ready()).await;
        ready.expect("in time").expect("the observer");
        bench.settle(SHORT).await.expect("back");
        let target = "orders::get".to_string();
        let mut acts = bench.close();
        acts.sort_by_key(|(_, id)| id.clone());
        assert_eq!(
            acts,
            [
                (Did::Registered, "orders::new".into()),
                (Did::Observed { target }, "stock::take".into()),
            ]
        );
    });
}

/// An error in place of the answer: the worker goes on with its connection, and the engine has no
/// call.
#[test]
#[serial_test::serial(fx_check_calls)]
fn an_error_in_place_of_an_answer_reaches_the_worker() {
    on_bench(async |bench| {
        let error = CallError::Answer {
            code: "TIMEOUT".into(),
            message: "no answer".into(),
        };
        let info = "engine::functions::info";
        bench.open(&[fails(info, error, Some(1))]);
        let asked = json!({ "function_id": "stock::take" });
        let error = call(&bench.orders, info, asked.clone()).await;
        let error = error.expect_err("the error of the case");
        assert!(
            error.contains("TIMEOUT") && error.contains("no answer"),
            "{error}"
        );
        call(&bench.orders, info, asked).await.expect("the engine");
        let seen = bench.settle(LIMITS).await.expect("no wait");
        let calls = seen.iter().filter(|call| call.function_id == info);
        assert_eq!(calls.count(), 1);
        let taken = bench.relay.close();
        assert_eq!(taken.stopped.len(), 1);
        let line = bench.calls.stopped(TARGET, &taken.stopped[0], true);
        // As the line of the call that went well, but for who says it, and each call has an id of its own.
        let well = seen.iter().find(|call| call.function_id == info);
        let mut well = well.expect("the call").clone();
        assert!(line.invocation_id.is_some() && line.invocation_id != well.invocation_id);
        (well.at_ms, well.stopped) = (line.at_ms, true);
        well.invocation_id = line.invocation_id.clone();
        assert_eq!(line, well);
        bench.calls.close_cut(taken.restarts);
        assert!(bench.calls.refusals().is_empty());
    });
}

/// Two functions of the worker need the same value: the call of the first one waits, and the one of
/// the second one gets its answer. Then the first one fails.
#[test]
#[serial_test::serial(fx_check_calls)]
fn a_call_waits_while_the_same_call_of_another_function_goes_on() {
    on_bench(async |bench| {
        const TAKE: &str = "stock::take";
        let denied = CallError::Answer {
            code: "DENIED".into(),
            message: "no value".into(),
        };
        bench.open(&[fails(TAKE, denied, Some(1))]);
        bench.relay.hold(&[CallWait {
            function: TAKE.into(),
            peer: None,
            after: 0,
            steps: Vec::new(),
        }]);
        let orders = bench.orders.clone();
        let first = tokio::spawn(async move { call(&orders, TAKE, json!({ "n": 1 })).await });
        let held = tokio::time::timeout(WAIT, bench.relay.waiting()).await;
        let second = call(&bench.orders, TAKE, json!({ "n": 2 })).await;
        assert_eq!(second.expect("stock")["n"], 2);
        assert!(!first.is_finished());
        bench.relay.go(&held.expect("a call that waits"));
        let error = first.await.expect("the call").expect_err("it fails");
        assert!(error.contains("DENIED"), "{error}");

        let seen = bench.settle(LIMITS).await.expect("no wait");
        let calls = seen.iter().filter(|call| call.function_id == TAKE);
        assert_eq!(calls.count(), 1, "the engine has the second one only");
        let taken = bench.relay.close();
        assert_eq!((taken.stopped.len(), taken.waited.len()), (1, 1));
        bench.calls.close_cut(taken.restarts);
        assert!(bench.calls.refusals().is_empty());
    });
}

/// A case that comes from an observer: the function gets the payload, the metadata and the baggage
/// of the case, an activation, and no worker as its caller. The check gets its answer. No worker can
/// call the function of the check, and the record has nothing of the worker for it.
#[test]
#[serial_test::serial(fx_check_calls)]
fn a_case_can_come_from_an_observer_of_the_check() {
    on_bench(async |bench| {
        let observers = Observers::new(bench.stack.client());
        bench.orders.register_function(
            "orders::who",
            RegisterFunction::new_async(|asked: Value| async move {
                let by = iii_sdk::current_invocation().expect("an invocation");
                if asked["fail"] == true {
                    return Err(iii_sdk::Error::Handler("no".into()));
                }
                if asked["slow"] == true {
                    tokio::time::sleep(Duration::from_millis(700)).await;
                }
                let baggage = iii_helpers::observability::get_all_baggage();
                Ok::<_, iii_sdk::Error>(json!({
                    "asked": asked,
                    "worker": by.caller.and_then(|caller| caller.worker_id),
                    "observer": by.activation.is_some(),
                    "metadata": by.metadata,
                    "session": baggage.get("session"),
                }))
            }),
        );
        let mine = RegisterFunction::new_async(|_: Value| async { Ok::<_, iii_sdk::Error>(0) });
        bench
            .orders
            .register_function("orders::mine", mine.private());
        let client = bench.stack.client();
        let up = bench.calls.wait_up(client, TARGET, WAIT, |record| {
            record.has_all(["orders::who", "orders::mine"])
        });
        up.await.expect("up");
        let case = |function: &str, metadata: Value| Case {
            function: function.into(),
            name: "from an observer".into(),
            metadata: serde_json::from_value(metadata).expect("metadata"),
            baggage: [("session".to_string(), "s-1".to_string())].into(),
            caller: Some(CallFrom::Observer),
            ..Case::default()
        };
        // The worker of an activation is the one of the observed function: here the check.
        let answer = bench.stack.call("orders::who", json!({}), WAIT).await;
        let answer = answer.expect("the answer");
        assert_eq!(answer["observer"], false);
        let of_check = answer["worker"].as_str().expect("the check");
        let short = Duration::from_millis(100);
        let answer = bench
            .stack
            .call("orders::who", json!({ "slow": true }), short);
        ends_later(answer.await, &bench.stack, &mut bench.calls).await;
        for metadata in [Value::Null, json!({ "tenant": "a" })] {
            let case = case("orders::who", metadata.clone());
            let through = observers.open(&bench.stack, &bench.calls, TARGET, &case);
            let through = through.await.expect("an observer").expect("an observer");
            let answer = through.call(&bench.stack, &case, json!({ "n": 1 }), WAIT);
            assert_eq!(
                answer.await.expect("the answer"),
                json!({ "asked": { "n": 1 }, "worker": of_check, "observer": true,
                        "metadata": metadata, "session": "s-1" })
            );
            let answer = through.call(&bench.stack, &case, json!({ "fail": true }), WAIT);
            let error = answer.await.expect_err("no").to_string();
            assert!(error.contains("no"), "{error}");
            let answer = through.call(&bench.stack, &case, json!({ "slow": true }), short);
            ends_later(answer.await, &bench.stack, &mut bench.calls).await;
            through.close().await;
        }
        // An observer of another worker cannot call a private function.
        let case = case("orders::mine", Value::Null);
        let error = observers.open(&bench.stack, &bench.calls, TARGET, &case);
        let error = error.await.err().expect("refused");
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        assert!(error.to_string().contains("orders::mine"), "{error}");
        let calls = bench.calls.read(bench.stack.client()).await;
        let calls = calls.expect("the record");
        assert!(
            calls.iter().all(|call| call.caller.worker != TARGET),
            "{calls:?}"
        );
        let ended = bench.calls.read_events(bench.stack.client()).await;
        ended.expect("the observers");
        let refusals = bench.calls.refusals();
        assert!(refusals.refused.is_empty() && refusals.events.is_empty());
        let refused = call(&bench.orders, SOURCE, json!({})).await;
        assert!(refused.expect_err("refused").contains("FORBIDDEN"));
    });
}

/// The call of `orders::who` had no answer in its time. The check knows it, and reads when it ends.
async fn ends_later(answer: Result<Value, iii_sdk::Error>, stack: &Stack, calls: &mut CallsReader) {
    assert!(matches!(answer, Err(iii_sdk::Error::Timeout)), "{answer:?}");
    calls.read(stack.client()).await.expect("the record");
    let open = calls.not_answered("orders::who");
    assert_eq!(open.len(), 1, "{open:?}");
    let read = calls.read_to_answer(stack.client(), ("orders::who", &open), WAIT);
    assert!(read.await.expect("the record").1);
    assert!(calls.not_answered("orders::who").is_empty());
}

/// The client of the check may call each function of its engine. So it makes no observer for one
/// that is not of the worker under test: nothing runs.
#[test]
#[serial_test::serial(fx_check_calls)]
fn an_observer_of_the_check_calls_only_the_worker_under_test() {
    const OTHERS: [&str; 5] = [
        "sandbox::run",
        "configuration::set",
        "engine::calls::set",
        "stock::take",
        "nobody::has",
    ];
    on_bench(async |bench| {
        let observers = Observers::new(bench.stack.client());
        for id in OTHERS {
            let case = Case {
                function: id.into(),
                caller: Some(CallFrom::Observer),
                ..Case::default()
            };
            let through = observers.open(&bench.stack, &bench.calls, TARGET, &case);
            let error = through.await.err().expect(id);
            assert_eq!(error.code(), "FX_BAD_REQUEST", "{id}: {error}");
            assert!(error.to_string().contains(id), "{error}");
        }
        let listed = bench.stack.call("engine::observers::list", json!({}), WAIT);
        let listed = listed.await.expect("the observers")["observers"].take();
        assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
        let calls = bench.calls.read(bench.stack.client()).await;
        let calls = calls.expect("the record");
        let of_others = calls.iter().filter(|c| OTHERS.contains(&&*c.function_id));
        assert_eq!(of_others.count(), 0, "{calls:?}");
    });
}

/// An entry names a function, and the check never calls it: the engine gets no call of it.
#[test]
#[serial_test::serial(fx_check_calls)]
fn the_check_calls_no_function_that_an_entry_names() {
    on_bench(async |bench| {
        let error = CallError::Answer {
            code: "NO".into(),
            message: "not now".into(),
        };
        let ids = ["sandbox::run", "configuration::set", "stock::take"];
        let [run, set, take] = ids;
        bench.open(&[
            fails(run, error.clone(), None),
            fails(set, restart(), Some(1)),
            fails(take, error, None),
        ]);
        for id in [run, take] {
            let answer = call(&bench.orders, id, json!({})).await;
            assert!(answer.expect_err(id).contains("NO"), "{id}");
        }
        lost(&bench.orders, set).await;
        let mut calls = bench.settle(LIMITS).await.expect("the worker is back");
        let more = bench.calls.read(bench.stack.client()).await;
        calls.extend(more.expect("the record"));
        let named = calls.iter().filter(|c| ids.contains(&&*c.function_id));
        assert_eq!(named.count(), 0, "{calls:?}");
        assert!(bench.calls.refusals().refused.is_empty());
    });
}

/// Each `engine::*` that this engine hosts, and one that it does not have, with a mock: the reads get
/// it, and no other one. The list of the observers gets it only for a function of the worker.
#[test]
#[serial_test::serial(fx_check_calls)]
fn a_mock_answers_only_the_reads_of_the_engine() {
    on_bench(async |bench| {
        let client = bench.stack.client();
        let asked = json!({ "include_internal": true, "prefix": "engine::" });
        let listed = bench
            .stack
            .call("engine::functions::list", asked, WAIT)
            .await;
        let listed = listed.expect("the functions")["functions"].take();
        let listed = listed.as_array().expect("a list").iter();
        let mut ids: Vec<&str> = listed
            .map(|row| row["function_id"].as_str().expect("an id"))
            .collect();
        ids.push("engine::nobody::has");
        for some in [
            "engine::fx::seal",
            "engine::calls::set",
            "engine::workers::info",
        ] {
            assert!(ids.iter().any(|id| id.starts_with(some)), "{some}: {ids:?}");
        }
        let mocks = ids.iter().map(|id| {
            let mock = json!({ "type": "function", "function": id,
                               "response": { "error": { "code": "MOCKED", "message": "" } } });
            serde_json::from_value(mock).expect("a mock")
        });
        let mocks = FunctionMocks::of(&mocks.collect::<Vec<Obj>>());
        set_mocks(client, &mocks).await.expect("the mocks");
        let mut mocked = Vec::new();
        for id in &ids {
            let answer = call(&bench.orders, id, json!({})).await;
            if answer.is_err_and(|error| error.contains("MOCKED")) {
                mocked.push(*id);
            }
        }
        mocked.sort_unstable();
        assert_eq!(
            mocked,
            [
                "engine::functions::info",
                "engine::functions::list",
                "engine::workers::info",
                "engine::workers::list"
            ]
        );

        let list = "engine::observers::list";
        let own = json!({ "function_id": "orders::get" });
        let answer = call(&bench.orders, list, own).await;
        assert!(answer.is_err_and(|error| error.contains("MOCKED")));
        let of_stock = json!({ "function_id": "stock::take" });
        let tenant = json!({ "function_id": "orders::get", "namespace": "tenant" });
        for closed in [&of_stock, &tenant] {
            let error = call(&bench.orders, list, closed.clone()).await;
            let error = error.expect_err("the engine refuses it");
            assert!(error.contains("not allowed"), "{closed}: {error}");
        }
        // The check itself gets the real one.
        let listed = call(client, list, of_stock).await.expect("the observers");
        let listed = listed["observers"].as_array().expect("a list");
        assert_eq!(listed.len(), 1, "{listed:?}");
    });
}

/// The mocks of a run, as the check gives them to the engine: they answer when no case runs, and
/// after the ones of a case. A call that they do not match goes on, and nobody has its function.
/// The record says which calls a function of the worker made.
#[test]
#[serial_test::serial(fx_check_calls)]
fn a_mock_of_the_run_answers_in_each_step_and_hides_no_error() {
    on_bench(async |bench| {
        const READ: &str = "vault::read";
        let mock = |answer: &str, request: Value| -> Vec<Obj> {
            let mock = json!([{ "type": "function", "function": READ, "request": request,
                                "response": { "result": answer } }]);
            serde_json::from_value(mock).expect("mocks")
        };
        let of_run = mock("run", json!({ "payload": { "name": "a" } }));
        let no_case = FunctionMocks::default().and_run(&of_run);
        let in_case = FunctionMocks::of(&mock("case", json!({}))).and_run(&of_run);

        let orders = bench.orders.clone();
        let reads = move |asked: Value| {
            let orders = orders.clone();
            async move { orders.call(CallRequest::new(READ, asked)).await }
        };
        bench
            .orders
            .register_function("orders::reads", RegisterFunction::new_async(reads));
        let client = bench.stack.client();
        let up = |record: &CallsReader| record.has_all(["orders::reads"]);
        let up = bench.calls.wait_up(client, TARGET, WAIT, up);
        up.await.expect("the function");

        let ask = |name: &str| json!({ "name": name });
        for (mocks, answer) in [(&no_case, "run"), (&in_case, "case"), (&no_case, "run")] {
            set_mocks(client, mocks).await.expect("the mocks");
            let read = call(&bench.orders, READ, ask("a")).await;
            assert_eq!(read, Ok(json!(answer)));
            let read = call(client, "orders::reads", ask("a")).await;
            assert_eq!(read, Ok(json!(answer)));
            let calls = bench.calls.read(client).await.expect("the record");
            let known = |id: &str| bench.calls.is_worker_function(id);
            let parts = calls_of(TARGET, &calls, known, mocks);
            // The one of the function, and with the mock of the case each call.
            let of_function: Vec<_> = parts.called_by.iter().collect();
            assert_eq!(of_function.len(), 1, "{parts:?}");
            assert_eq!(
                of_function[0].caller_function.as_deref(),
                Some("orders::reads")
            );
            match answer {
                "run" => {
                    assert_eq!(
                        (parts.loose, parts.calls),
                        (vec![READ.into()], vec![READ.into()])
                    );
                    assert_eq!((parts.used.len(), parts.used_of_run.len()), (0, 1));
                }
                _ => {
                    assert_eq!((parts.loose.len(), parts.calls.len()), (0, 2));
                    assert_eq!((parts.used.len(), parts.used_of_run.len()), (1, 0));
                }
            }
        }

        let error = call(&bench.orders, READ, ask("b")).await;
        let error = error.expect_err("no mock and no worker");
        assert!(error.contains(READ), "{error}");
        let calls = bench.calls.read(client).await.expect("the record");
        let parts = calls_of(TARGET, &calls, |_| false, &no_case);
        assert!(
            parts.loose.is_empty() && parts.calls.is_empty(),
            "{parts:?}"
        );
        assert!(
            matches!(&parts.engine[..], [call] if call.nobody),
            "{parts:?}"
        );
    });
}

/// The end of a wait is an error, and no grade.
#[test]
#[serial_test::serial(fx_check_calls)]
fn a_wait_that_ends_is_an_error() {
    on_bench(async |bench| {
        bench.open(&[fails("stock::take", restart(), Some(2))]);
        lost(&bench.orders, "stock::take").await;
        let error = bench.settle(SHORT).await.expect_err("one call only");
        let error = error.to_string();
        assert!(
            error.starts_with(
                "the `restart` at a call of `stock::take` did not happen as often as its `fails` \
                 says: it happened 1 times."
            ),
            "{error}"
        );
        assert_eq!(bench.close(), []);

        // It does not come back.
        bench.open(&[fails("stock::take", restart(), Some(1))]);
        lost(&bench.orders, "stock::take").await;
        bench.orders.shutdown_async().await;
        let error = bench.settle(SHORT).await.expect_err("it is gone");
        assert!(matches!(error, FxError::WorkerNotUp { .. }), "{error}");
        let acts = bench.close();
        assert!(
            acts.contains(&(Did::Released, "orders::get".into())),
            "{acts:?}"
        );
    });
}

fn keeper(root: &Path) -> PathBuf {
    copy(root, "keeper")
}

/// A copy of a worker of `calls-e2e` in `root`: the check writes interface.json.
fn copy(root: &Path, name: &str) -> PathBuf {
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/iii-compose/tests/fx/calls-e2e");
    let (source, folder) = (source.join(name), root.join(name));
    std::fs::create_dir_all(folder.join("src")).expect("mkdir");
    for file in [
        "package.json",
        "iii.worker.yaml",
        "cases.json",
        "src/worker.ts",
    ] {
        std::fs::copy(source.join(file), folder.join(file)).expect(file);
    }
    folder
}

/// Changes the cases of a copy.
fn change_cases(folder: &Path, change: impl FnOnce(&mut Vec<Value>)) {
    let path = folder.join("cases.json");
    let text = std::fs::read_to_string(&path).expect("the cases");
    let mut cases: Value = serde_json::from_str(&text).expect("JSON");
    change(cases["cases"].as_array_mut().expect("the cases"));
    std::fs::write(&path, cases.to_string()).expect("write");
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

/// The grade says only what the cases showed: a call that the check stopped each time, with a type or
/// with none, went well in no case. A line that ran only behind a fault, and whose call can hide an
/// effect, counts as not run: the last call of `keeper::job` runs only when the engine starts again.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
#[serial_test::serial(fx_check_calls)]
fn the_cases_run_what_a_worker_does_when_its_engine_goes_away() {
    let root = tempfile::tempdir().expect("a temp root");
    let checked = check(keeper(root.path()));
    let checked = checked.unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    eprintln!("{checked:#}");
    let expected = [
        ("keeper::take", "confirmed"),
        ("keeper::lost", "declared"),
        ("keeper::silent", "declared"),
        ("keeper::job", "declared"),
        ("keeper::who", "confirmed"),
        ("keeper::names", "confirmed"),
    ];
    assert_eq!(grades(&checked), expected);
    let functions = checked["functions"].as_array().expect("functions");
    for function in functions {
        let left = match function["id"].as_str().expect("an id") {
            "keeper::lost" => json!({ "src/worker.ts": "51" }),
            "keeper::silent" => json!({ "src/worker.ts": "56" }),
            "keeper::job" => json!({ "src/worker.ts": "33" }),
            _ => json!({}),
        };
        assert_eq!(function["not_reached"], left, "{function:#}");
    }
    assert_eq!(checked["errors"], json!([]));
    let warnings = checked["warnings"].as_array().expect("warnings");
    let is_there = |text: &str| {
        let mut texts = warnings.iter().filter_map(Value::as_str);
        texts.any(|warning| warning.contains(text))
    };
    let not_seen = |id: &str| {
        let function = functions.iter().find(|f| f["id"] == id);
        function.expect(id)["not_seen"].to_string()
    };
    let silent = not_seen("keeper::silent");
    let why = "the check made its call of `bank::pay` fail in each case that made it";
    assert!(silent.contains(why), "{silent}");
    // Only this shows that the job saw the engine start again: a line that no case ran is in
    // `not_reached` too.
    let job = not_seen("keeper::job");
    let why = "src/worker.ts:33 ran only with a fault that the check made (case `the engine starts \
               again`)";
    assert!(job.contains(why), "{job}");
    assert!(!is_there("did not happen"), "{warnings:#?}");
}

/// The control of the test above: with no such case, the same functions have lines that no case ran.
/// `keeper::who` states no effect, so nobody knows what its line does.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
#[serial_test::serial(fx_check_calls)]
fn without_these_cases_the_lines_do_not_run() {
    let root = tempfile::tempdir().expect("a temp root");
    let folder = keeper(root.path());
    change_cases(&folder, |cases| {
        let mocks_read = |case: &Value| {
            let mut mocks = case["mocks"].as_array().into_iter().flatten();
            mocks.any(|mock| mock["function"] == "engine::workers::list")
        };
        cases.retain(|case| {
            case.get("fails").is_none() && case.get("caller").is_none() && !mocks_read(case)
        });
    });
    let checked = check(folder);
    let checked = checked.unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    let grades = grades(&checked);
    for function in [
        ("keeper::job", "declared"),
        ("keeper::take", "declared"),
        ("keeper::who", "unknown"),
        ("keeper::names", "declared"),
    ] {
        assert!(grades.contains(&function), "{checked:#}");
    }
}

/// The loop of `teller` calls another worker from its start on, and a mock of the run answers it: an
/// effect of no function, and a warning. It lowers only the functions that state no effect: they can
/// give a loop its work. The function that makes the same call has the effect. A line of `teller::open`
/// runs only when its call waits and then fails. The last line of `teller::reset` runs only when it is
/// called at that time: it does not count for it. A line of `teller::read` runs after a call of
/// `teller::write` that came while it waited: it counts for it, also with the write of the other one.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
#[serial_test::serial(fx_check_calls)]
fn a_mock_of_the_run_and_a_call_that_waits() {
    let root = tempfile::tempdir().expect("a temp root");
    let folder = copy(root.path(), "teller");
    let checked = check(folder.clone());
    let checked = checked.unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    eprintln!("{checked:#}");
    let all = ["name", "peek", "open", "reset", "read", "write", "stay"]
        .map(|name| format!("teller::{name}"));
    let states_no_effect = |id: &str| ["teller::name", "teller::stay"].contains(&id);
    let grade = |id: &str| match id == "teller::reset" || states_no_effect(id) {
        true => "declared",
        false => "confirmed",
    };
    let expected = all.iter().map(|id| (id.as_str(), grade(id)));
    assert_eq!(grades(&checked), expected.collect::<Vec<_>>());
    for function in checked["functions"].as_array().expect("functions") {
        let left = match function["id"] == "teller::reset" {
            true => json!({ "src/worker.ts": "45" }),
            false => json!({}),
        };
        assert_eq!(function["not_reached"], left, "{function:#}");
        let of_loop = "called `vault::watch` in no function after its start";
        let has_reason = function["not_seen"].to_string().contains(of_loop);
        let states_no_effect = states_no_effect(function["id"].as_str().expect("an id"));
        assert_eq!(has_reason, states_no_effect, "{function:#}");
    }
    assert_eq!(checked["errors"], json!([]));
    let of_loop = "a mock of the run answered calls of `vault::watch` that no function of `teller` \
                   made: interface.json has no effect for them.";
    let warnings = checked["warnings"].as_array().expect("warnings");
    assert!(warnings.contains(&json!(of_loop)), "{warnings:#?}");
    let interface = std::fs::read_to_string(folder.join("interface.json")).expect("the interface");
    let interface: Value = serde_json::from_str(&interface).expect("JSON");
    let functions = interface["functions"].as_array().expect("functions");
    let has_call = |id: &str| {
        let mut of_id = functions.iter().filter(|function| function["id"] == id);
        of_id.next().expect(id).to_string().contains("vault::watch")
    };
    assert_eq!(
        ["teller::name", "teller::peek"].map(has_call),
        [false, true]
    );

    // With no such mock no worker has the function, and each function is lowered, also the one that
    // states the call. A call of the check that does not end is an ERROR.
    let path = folder.join("cases.json");
    let text = std::fs::read_to_string(&path).expect("the cases");
    let mut cases: Value = serde_json::from_str(&text).expect("JSON");
    cases["mocks"].as_array_mut().expect("mocks").remove(0);
    let calls = json!([{ "call": { "function": "teller::stay", "payload": { "ms": 60000 },
                                   "wait": false } }]);
    let during = json!([{ "op": "call", "function": "vault::key", "do": calls }]);
    let late = json!({ "function": "teller::open", "name": "late", "during": during });
    cases["cases"].as_array_mut().expect("cases").push(late);
    std::fs::write(&path, cases.to_string()).expect("write");
    let checked = check(folder).unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    assert_eq!(
        grades(&checked)[1],
        ("teller::peek", "declared"),
        "{checked:#}"
    );
    let warnings = checked["warnings"].to_string();
    let lowers = "`teller` calls vault::watch while the cases run, in no function, and no worker of the \
                  run has it";
    assert!(warnings.contains(lowers), "{checked:#}");
    let of_late = "case `late`: the second call, of teller::stay, did not end: no answer in 10 s after \
                   the end of the case.";
    let errors = checked["errors"].to_string();
    assert!(errors.contains(of_late), "{checked:#}");
}

/// The code of `lister` is the same for each list, and each function has a case with the mock. The
/// engine refuses the list of a function of another worker, of no function, of another namespace, and
/// through a queue. Then the mock does not answer. A refused call lowers each function of the worker.
#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
#[serial_test::serial(fx_check_calls)]
fn a_mock_opens_no_list_of_observers_that_the_engine_closes() {
    let root = tempfile::tempdir().expect("a temp root");
    let folder = copy(root.path(), "lister");
    let checked = check(folder.clone());
    let checked = checked.unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    let all = ["own", "other", "none", "tenant", "queued"].map(|name| format!("lister::{name}"));
    let declared = all.iter().map(|id| (id.as_str(), "declared"));
    assert_eq!(
        grades(&checked),
        declared.collect::<Vec<_>>(),
        "{checked:#}"
    );
    let used = |id: &String| {
        let mocks = &checked["list"]["functions"][id]["mocks"];
        (mocks["given"].as_u64(), mocks["used"].as_u64())
    };
    let [own, others @ ..] = &all;
    assert_eq!(used(own), (Some(1), Some(1)), "{checked:#}");
    for id in others {
        assert_eq!(used(id), (Some(1), Some(0)), "{id}: {checked:#}");
    }

    // With no refused call, the case with the mock is a proof as each other one.
    change_cases(&folder, |cases| {
        cases.retain(|case| case["function"] == "lister::own")
    });
    let checked = check(folder).unwrap_or_else(|error| panic!("{}: {error}", error.code()));
    assert_eq!(
        grades(&checked)[0],
        ("lister::own", "confirmed"),
        "{checked:#}"
    );
}

/// A restart that does not happen, and a worker that ends when its engine goes away: an error, and
/// no `interface.json`.
#[test]
#[ignore = "boots microVMs: needs /dev/kvm or HVF, the network, and III_FX_SANDBOX_ADAPTER"]
#[serial_test::serial(fx_check_calls)]
fn a_restart_with_no_end_gives_no_grade() {
    let root = tempfile::tempdir().expect("a temp root");
    let folder = keeper(root.path());
    let restart = |function: &str| {
        json!({ "function": "keeper::job", "name": "no end", "fails": [
            { "op": "call", "function": function, "error": { "restart": {} }, "times": 1 }
        ] })
    };
    change_cases(&folder, |cases| *cases = vec![restart("stock::take")]);
    let error = check(folder.clone()).expect_err("no such call");
    eprintln!("{error}");
    assert_eq!(error.code(), "FX_BAD_REQUEST");
    let error = error.to_string();
    for text in ["case `no end`", "`stock::take`", "it happened 0 times"] {
        assert!(error.contains(text), "{error}");
    }
    assert!(!folder.join("interface.json").exists());

    let source = folder.join("src/worker.ts");
    let text = std::fs::read_to_string(&source).expect("the source");
    let ends = "    const done = await step().catch(() => process.exit(3))\n";
    let from = "    const done = await step().catch(() => undefined)\n";
    assert_eq!(text.matches(from).count(), 1);
    std::fs::write(&source, text.replace(from, ends)).expect("write");
    change_cases(&folder, |cases| {
        *cases = vec![restart("engine::workers::info")]
    });
    let error = check(folder.clone()).expect_err("the worker ended");
    eprintln!("{error}");
    assert_eq!(error.code(), "FX_WORKER_NOT_UP");
    assert!(error.to_string().contains("case `no end`"), "{error}");
    assert!(!folder.join("interface.json").exists());
}
