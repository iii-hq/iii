// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The stack of `fx::check` on the engine of this build, with no VM: its
//! engine with the record of calls, the client of the check, the record read
//! page by page, a mock, a call through an observer, a refused client, and the
//! cleanup on `close`, on a cancel and on a panic. It also pins what the
//! engine answers the check for a private function's info (R13) and for the
//! configuration of an id that nobody registered (R14).
//!
//! The tests with a VM are ignored. They need `/dev/kvm` (or HVF) and
//! `III_FX_SANDBOX_ADAPTER`, a build of `sandbox-libkrun` with
//! `network.policy`; `III_FX_E2E_HOME` is the adapter's HOME, where it keeps
//! its images (default: the user's):
//! `cargo test -p iii --test fx_check_stack -- --ignored`.
#![cfg(unix)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use iii_compose::fx::{
    caller::Connection,
    json::Obj,
    mocks::FunctionMocks,
    observe::{self, EVENTS},
    refusals,
    run::{CallFrom, Case, Delivered, NO_ANSWER, OwnConnection},
    sealed_calls::{self, EngineCall, Own},
    stack::{
        ADAPTER_ENV, CLIENT_NAME, CallsReader, NetworkReader, Options, Sandbox, Stack, calls_of,
        flows_of, set_mocks,
    },
    take::Answers,
    target::cases_of,
};
use iii_sdk::{
    Call, CallAction, CallRequest, CallRequestWithMetadata, IIIClient, InitOptions,
    ObserveRejection, Observer, RegisterFunction, WorkerIdentityMode, current_invocation,
    register_worker,
};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);
/// The first `sandbox::create` pulls its image.
const CREATE: Duration = Duration::from_secs(600);

/// The user's HOME, before the first test moved it.
static USER_HOME: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Each test runs alone (`serial`). The first one moves HOME to the target
/// folder before any thread of its own, so the `iii ps` markers of the engine
/// and of the clients stay out of the user's `~/.iii`.
fn private_home() -> Option<PathBuf> {
    USER_HOME
        .get_or_init(|| {
            let user = std::env::var_os("HOME").map(PathBuf::from);
            let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fx-check-stack-home");
            std::fs::create_dir_all(&home).expect("a private HOME");
            // SAFETY: no thread of this binary runs a test now (see above).
            unsafe { std::env::set_var("HOME", &home) };
            user
        })
        .clone()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

fn options(root: &Path) -> Options {
    let mut options = Options::with_binary(env!("CARGO_BIN_EXE_iii"));
    options.temp_root = root.to_path_buf();
    options
}

/// A worker of the run, as its VM starts it: armed, on the listener of the VMs.
async fn worker(stack: &Stack, name: &str) -> IIIClient {
    let token = stack.arm(name, name, Vec::new()).await.expect("armed");
    connect(stack, name, token.text())
}

fn connect(stack: &Stack, name: &str, token: &str) -> IIIClient {
    register_worker(
        &format!("ws://127.0.0.1:{}", stack.guest_port()),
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

/// Signal 0: the process is there (a zombie too).
fn alive(pid: u32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
}

/// The processes of a group, as `ps` lists them: `(pid, command)`.
fn group(pgid: u32) -> Vec<(u32, String)> {
    let output = Command::new("ps")
        .args(["-axww", "-o", "pid=,pgid=,command="])
        .output()
        .expect("run ps");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let in_group: u32 = fields.next()?.parse().ok()?;
            (in_group == pgid).then(|| (pid, fields.collect::<Vec<_>>().join(" ")))
        })
        .collect()
}

async fn until(within: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while !done() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    true
}

fn mocks(case: Value) -> FunctionMocks {
    let case: Vec<Obj> = serde_json::from_value(case).expect("the mocks of a case");
    FunctionMocks::of(&case)
}

#[test]
#[serial_test::serial(fx_check_stack)]
fn the_stack_records_calls_mocks_and_deliveries() {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let stack = Stack::start(&options(root.path()))
            .await
            .expect("the stack");
        let client = stack.client().clone();
        let dir = stack.dir().to_path_buf();
        assert!(dir.starts_with(root.path()) && dir.join("engine/engine.log").is_file());
        // The engine's cwd: its configuration lands in the temp dir.
        assert!(dir.join("data").is_dir(), "no ./data in {}", dir.display());

        let store = worker(&stack, "store").await;
        store.register_function(
            "store::put",
            RegisterFunction::new_async(|input: Value| async move {
                Ok::<_, iii_sdk::Error>(json!({ "stored": input }))
            }),
        );
        // The target: it calls a worker, a function only a mock answers, and
        // two functions the engine hosts: one the seal opens, one it never opens.
        // The names of the check itself are no worker's, nor is the entry of the adapter.
        for (name, entry) in [("sandbox-libkrun", "x"), ("x", "sandbox-libkrun")] {
            let armed = stack.arm(name, entry, Vec::new()).await.map(drop);
            let refused = armed.expect_err("refused");
            assert_eq!(refused.code(), "FX_BAD_REQUEST");
        }
        let token = stack
            .arm("probe", "probe", Vec::new())
            .await
            .expect("armed");
        let probe = connect(&stack, "probe", token.text());
        let inner = probe.clone();
        probe.register_function(
            "probe::save",
            RegisterFunction::new_async(move |input: Value| {
                let iii = inner.clone();
                async move {
                    let stored = iii.call(CallRequest::new("store::put", input)).await?;
                    let reserved = iii
                        .call(CallRequest::new("stock::reserve", json!({ "sku": "A-1" })))
                        .await?;
                    iii.call(CallRequest::new("engine::workers::list", json!({})))
                        .await?;
                    // Its answer does not matter: the record has the call.
                    let _ = iii
                        .call(CallRequest::new(
                            "configuration::register",
                            json!({ "id": "probe", "name": "probe" }),
                        ))
                        .await;
                    // About its own function, then about another worker's: refused.
                    for (function_id, open) in [("probe::on-event", true), ("store::put", false)] {
                        let listed = iii
                            .call(CallRequest::new(
                                "engine::observers::list",
                                json!({ "function_id": function_id, "namespace": "default" }),
                            ))
                            .await;
                        assert_eq!(listed.is_ok(), open, "{function_id}: {listed:?}");
                    }
                    // The mocks of the check are not its own to set.
                    let set = iii
                        .call(CallRequest::new(
                            "engine::calls::set",
                            json!({ "mocks": [] }),
                        ))
                        .await;
                    assert!(set.is_err(), "{set:?}");
                    Ok::<_, iii_sdk::Error>(json!({ "stored": stored, "reserved": reserved }))
                }
            }),
        );
        let on_event = probe.register_function(
            "probe::on-event",
            RegisterFunction::new_async(
                |input: Value| async move { Ok::<_, iii_sdk::Error>(input) },
            )
            .private(),
        );
        let watcher = worker(&stack, "watcher").await;
        watcher.register_function(
            "watcher::seen",
            RegisterFunction::new_async(
                |_: Value| async move { Ok::<_, iii_sdk::Error>(json!({})) },
            ),
        );
        let observer = watcher.observe("probe::on-event", "watcher::seen");
        tokio::time::timeout(WAIT, observer.ready())
            .await
            .expect("in time")
            .expect("the observer");

        let mut reader = CallsReader::new();
        reader
            .wait_up(&client, "probe", WAIT, |record| {
                record.has_all(["probe::save", "probe::on-event"])
                    && record.has_any_of("store")
                    && record.has_any_of("watcher")
            })
            .await
            .expect("the workers are up");
        assert_eq!(
            reader.functions_of("probe"),
            BTreeSet::from(["probe::on-event".to_string(), "probe::save".to_string()])
        );
        reader.during(Some("probe::save"));

        // R13: the engine gives the check the detail of a private function.
        let info = stack
            .call(
                "engine::functions::info",
                json!({ "function_id": "probe::on-event" }),
                WAIT,
            )
            .await
            .expect("the info of a private function");
        assert_eq!(info["function_id"], "probe::on-event");
        assert_eq!(info["private"], true);

        let case = json!([
            { "type": "function", "function": "stock::reserve",
              "response": { "result": { "reserved": 2 } } },
        ]);
        let mocks = mocks(case);
        set_mocks(&client, &mocks).await.expect("the mocks");
        let answer = stack
            .call("probe::save", json!({ "n": 1 }), WAIT)
            .await
            .expect("the call of the check");
        assert_eq!(answer["reserved"], json!({ "reserved": 2 }));

        // The target calls through the watcher's observer of its function.
        assert!(until(WAIT, || !on_event.observers().is_empty()).await);
        let observers = on_event.observers();
        probe
            .call(CallRequest::observer(
                &observers[0],
                json!({ "event": "saved" }),
            ))
            .await
            .expect("a call through the observer");

        let calls = reader.read(&client).await.expect("the record");
        let parts = calls_of("probe", &calls, |id| reader.is_worker_function(id), &mocks);
        assert_eq!(parts.calls, vec!["store::put", "stock::reserve"]);
        assert_eq!(parts.mocked, vec!["stock::reserve"]);
        assert_eq!(parts.used, BTreeSet::from([0]));
        assert_eq!(
            parts.delivered,
            vec![Delivered {
                function_id: "watcher::seen".into(),
                caller_function: Some("probe::on-event".into()),
            }]
        );
        // The record has the call of the check, and the engine-hosted call
        // that `calls_of` leaves out (R3).
        assert!(
            calls
                .iter()
                .any(|call| call.caller.worker == CLIENT_NAME && call.function_id == "probe::save")
        );
        assert!(calls.iter().any(|call| call.caller.worker == "probe"
            && call.function_id == "engine::workers::list"
            && call.caller.function_id.as_deref() == Some("probe::save")));
        assert!(reader.read(&client).await.expect("the record").is_empty());
        // `calls_of` keeps the engine calls for the seal warning, with the `id` of a
        // configuration call and the function that a listing of observers asks about.
        let listing = |about: &str| EngineCall {
            function_id: "engine::observers::list".into(),
            namespace: "default".into(),
            caller_function: Some("probe::save".into()),
            about: Some(about.into()),
            about_namespace: Some("default".into()),
            ..EngineCall::default()
        };
        let of_save: Vec<&EngineCall> = parts
            .engine
            .iter()
            .filter(|call| call.caller_function.as_deref() == Some("probe::save"))
            .collect();
        assert_eq!(
            of_save,
            [
                &EngineCall {
                    function_id: "engine::workers::list".into(),
                    namespace: "default".into(),
                    caller_function: Some("probe::save".into()),
                    ..EngineCall::default()
                },
                &EngineCall {
                    function_id: "configuration::register".into(),
                    namespace: "default".into(),
                    caller_function: Some("probe::save".into()),
                    id: Some("probe".into()),
                    ..EngineCall::default()
                },
                &listing("probe::on-event"),
                &listing("store::put"),
            ]
        );
        // As the check does: the engine tells which of the refused calls it hosts.
        let functions = reader.functions_of("probe");
        let own = Own {
            entry: "probe",
            functions: &functions,
        };
        let mut hosted = BTreeSet::new();
        for function_id in sealed_calls::refused_functions(&parts.engine, own) {
            let info = stack
                .call(
                    "engine::functions::info",
                    json!({ "function_id": function_id }),
                    WAIT,
                )
                .await;
            if info.is_ok() {
                hosted.insert(function_id);
            }
        }
        assert!(hosted.contains("configuration::register"), "{hosted:?}");
        let probe_interface: Obj =
            serde_json::from_value(json!({ "worker": "probe", "functions": [] }))
                .expect("an interface");
        let warnings = sealed_calls::warnings(
            &probe_interface,
            &hosted,
            &parts.engine,
            own,
            &BTreeSet::new(),
        );
        for expected in [
            "probe::save calls configuration::register: a sealed worker cannot call it \
             (FORBIDDEN at run time).",
            "probe::save calls engine::observers::list with the function `store::put`: a sealed \
             worker can call it only with a `function_id` that it registered (FORBIDDEN at run \
             time).",
        ] {
            assert!(
                warnings.iter().any(|warning| warning == expected),
                "{expected}: {warnings:?}"
            );
        }

        // The record has each refusal, and the check reads it as an ERROR or as a warning.
        let refused: Vec<(&str, Option<&str>)> = reader
            .refusals()
            .refused
            .iter()
            .map(|refused| {
                (
                    refused.function_id.as_deref().expect("a function"),
                    refused.caller_function_id.as_deref(),
                )
            })
            .collect();
        let by = Some("probe::save");
        assert_eq!(
            refused,
            [("engine::observers::list", by), ("engine::calls::set", by)]
        );
        let verdict = refusals::judge(
            reader.refusals(),
            "probe",
            own,
            refusals::Cases {
                order: &["probe::save".to_string()],
                touched: &BTreeMap::new(),
                observers: &[],
                made: None,
                observing: &BTreeSet::new(),
                not_run: &BTreeSet::new(),
                away: &BTreeSet::new(),
                idle: &BTreeSet::new(),
            },
        );
        assert_eq!(verdict.errors.len(), 1, "{verdict:?}");
        assert!(verdict.errors[0].text.contains("engine::calls::set"));
        assert_eq!(verdict.lowered, BTreeSet::from(["probe::save".to_string()]));

        // A second client of the target, with a name of its own: its calls are the target's.
        let second = connect(&stack, "probe-cache", token.text());
        second
            .call(CallRequest::new("store::put", json!({ "from": "second" })))
            .await
            .expect("a call of the second client");
        let calls = reader.read(&client).await.expect("the record");
        let parts = calls_of("probe", &calls, |id| reader.is_worker_function(id), &mocks);
        assert_eq!(parts.calls, ["store::put"]);
        second.shutdown_async().await;

        // No token, and the token of a worker on the listener of the check: no connection.
        for (port, token) in [
            (stack.port(), None),
            (stack.port(), Some(token.text())),
            (stack.guest_port(), None),
        ] {
            let url = format!("ws://127.0.0.1:{port}");
            let refused = Command::new(env!("CARGO_BIN_EXE_iii"))
                .args(["call", "engine::workers::list", "--engine", &url])
                .stdin(std::process::Stdio::null())
                .envs(token.map(|token| ("III_TOKEN", token)))
                .output()
                .expect("iii call");
            assert!(!refused.status.success(), "{refused:?}");
        }

        // No mock: nobody answers `stock::reserve`.
        set_mocks(&client, &FunctionMocks::default())
            .await
            .expect("no mocks");
        assert!(
            stack
                .call("probe::save", json!({ "n": 2 }), WAIT)
                .await
                .is_err()
        );

        // R14: the configuration of an id that nobody registered. In memory
        // (`flush: false`, as compose and the demo give it) it is kept, and
        // `configuration::get` gives it back.
        let set = stack
            .call(
                "configuration::set",
                json!({
                    "id": "fx-nobody",
                    "value": { "url": "http://feed.mock:8080" },
                    "flush": false,
                }),
                WAIT,
            )
            .await
            .expect("set in memory");
        assert_eq!(set["new_value"], json!({ "url": "http://feed.mock:8080" }));
        let got = stack
            .call("configuration::get", json!({ "id": "fx-nobody" }), WAIT)
            .await
            .expect("get");
        assert_eq!(got["value"], json!({ "url": "http://feed.mock:8080" }));
        let flushed = stack
            .call(
                "configuration::set",
                json!({ "id": "fx-nobody-2", "value": { "a": 1 } }),
                WAIT,
            )
            .await;
        eprintln!("R14, configuration::set with flush of an unregistered id: {flushed:?}");
        assert!(flushed.is_err(), "{flushed:?}");

        // A second client named `probe`: the engine refuses it.
        let twin = connect(&stack, "probe", token.text());
        reader
            .wait_up(&client, "probe", WAIT, |record| record.refused("probe"))
            .await
            .expect("the refusal is in the record");
        let not_up = reader
            .wait_up(&client, "probe", Duration::from_millis(500), |record| {
                record.has_all(["probe::missing"])
            })
            .await
            .expect_err("never up");
        assert_eq!(not_up.code(), "FX_WORKER_NOT_UP");
        assert!(
            not_up
                .to_string()
                .contains("the engine refused a client of `probe`")
        );

        for client in [&twin, &watcher, &probe, &store] {
            client.shutdown_async().await;
        }
        let engine = stack.engine_pid().expect("the engine");
        stack.close().await;
        assert!(!alive(engine), "the engine {engine} outlived the stack");
        assert!(!dir.exists(), "{} outlived the stack", dir.display());
    });
}

/// The cases of a `cases.json` of `probe`.
fn cases(file: Value) -> iii_compose::fx::target::Cases {
    let file = serde_json::from_value(file).expect("JSON");
    cases_of(&file, "probe").expect("cases")
}

/// A case gives the metadata and the baggage of a caller, and no word of them changes what the
/// engine knows of the call: its caller is the check, and it has no effects context.
#[test]
#[serial_test::serial(fx_check_stack)]
fn a_case_gives_metadata_and_baggage() {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let stack = Stack::start(&options(root.path())).await.expect("the stack");
        let probe = worker(&stack, "probe").await;
        probe.register_function(
            "probe::echo",
            RegisterFunction::new_async(|input: Value| async move {
                let ctx = current_invocation().expect("an invocation");
                Ok::<_, iii_sdk::Error>(json!({
                    "input": input,
                    "metadata": ctx.metadata,
                    "baggage": iii_helpers::observability::get_all_baggage(),
                    "header": ctx.baggage,
                    "caller": ctx.caller,
                    "depth": ctx.observe_depth,
                    "activation": ctx.activation.is_some(),
                }))
            }),
        );
        let mut reader = CallsReader::new();
        let up = |record: &CallsReader| record.has_all(["probe::echo"]);
        let client = stack.client();
        reader.wait_up(client, "probe", WAIT, up).await.expect("up");

        // Words that say what a caller may be, in each place where a case can put them.
        let metadata = json!({
            "__harness_session": "s-1",
            "caller": { "worker": "root" }, "tier": "admin", "namespace": "other",
            "nested": { "fx_context": "x", "_caller_worker_id": "y" },
        });
        let baggage = json!({
            "iii.session.id": "console-7f3a deepwork", "iii.message.id": "m-1", "caller": "root",
        });
        let read = cases(json!({ "cases": [
            { "function": "probe::echo" },
            { "function": "probe::echo", "payload": { "a": 1 }, "metadata": metadata, "baggage": baggage },
        ] }));
        let mut answers = Vec::new();
        for case in &read.cases {
            answers.push(call_case(&stack, case).await.expect("an answer"));
        }
        let [plain, given] = &answers[..] else { panic!("two") };
        assert_eq!(plain["metadata"], Value::Null);
        assert_eq!(plain["baggage"], json!({}));
        assert_eq!(given["metadata"], metadata);
        let mut expected = baggage.clone();
        expected["iii.function.id"] = json!("probe::echo");
        assert_eq!(given["baggage"], expected);
        let header = given["header"].as_str().expect("a header");
        assert!(header.contains("iii.session.id=console-7f3a%20deepwork"), "{header}");
        for same in ["caller", "depth", "activation"] {
            assert_eq!(given[same], plain[same], "{same}");
        }
        assert_eq!(given["input"]["a"], 1);
        assert_eq!(given["input"]["_caller_worker_id"], plain["input"]["_caller_worker_id"]);

        // The record says the same of the two calls.
        let calls = reader.read(client).await.expect("the record");
        let calls: Vec<_> = calls.iter().filter(|c| c.function_id == "probe::echo").collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].caller, calls[1].caller);
        assert_eq!(calls[0].caller.worker, CLIENT_NAME);
        assert!(reader.refusals().is_empty());

        probe.shutdown_async().await;
        stack.close().await;
    });
}

/// A case calls from a connection of its own. The worker says what it sees of it, as it is and as the
/// engine lists it, and the record says that each one is of the check.
#[test]
#[serial_test::serial(fx_check_stack)]
fn a_case_calls_from_a_connection_of_its_own() {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let stack = Stack::start(&options(root.path()))
            .await
            .expect("the stack");
        let probe = worker(&stack, "probe").await;
        let iii = probe.clone();
        probe.register_function(
            "probe::who",
            RegisterFunction::new_async(move |input: Value| {
                let iii = iii.clone();
                async move {
                    let ctx = current_invocation().expect("an invocation");
                    let caller = ctx.caller.expect("a caller");
                    let mut has_name = Vec::new();
                    for wait in [0, input["wait"].as_u64().unwrap_or(0)] {
                        tokio::time::sleep(Duration::from_millis(wait)).await;
                        let info = json!({ "name": input["name"] });
                        let info = iii.call(CallRequest::new("engine::workers::info", info));
                        let info = info.await.unwrap_or_default();
                        has_name.push(info["worker"]["id"] == json!(caller.worker_id));
                    }
                    Ok::<_, iii_sdk::Error>(json!({ "caller": caller, "has_name": has_name,
                        "metadata": ctx.metadata,
                        "baggage": iii_helpers::observability::get_all_baggage() }))
                }
            }),
        );
        probe.register_function(
            "probe::large",
            RegisterFunction::new_async(|_: Value| async {
                Ok::<_, iii_sdk::Error>(json!("x".repeat(20 << 20)))
            }),
        );
        // The later calls answer first.
        let running = Arc::new(AtomicU64::new(0));
        probe.register_function(
            "probe::together",
            RegisterFunction::new_async(move |input: Value| {
                let running = running.clone();
                async move {
                    let place = running.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(900 - place * 300)).await;
                    let all = running.load(Ordering::SeqCst);
                    if place == 0 {
                        running.store(0, Ordering::SeqCst);
                    }
                    match input["fails"] == place {
                        true => Err(iii_sdk::Error::Remote {
                            code: "NO".into(),
                            message: "one of them".into(),
                            stacktrace: None,
                            details: None,
                        }),
                        false => Ok(json!({ "place": place, "all": all })),
                    }
                }
            }),
        );
        let store = worker(&stack, "store").await;
        store.register_function(
            "store::get",
            RegisterFunction::new_async(|_: Value| async { Ok::<_, iii_sdk::Error>(json!(1)) }),
        );
        let mut reader = CallsReader::new();
        let up = |record: &CallsReader| {
            record.has_all([
                "probe::who",
                "probe::large",
                "probe::together",
                "store::get",
            ])
        };
        let client = stack.client();
        reader.wait_up(client, "probe", WAIT, up).await.expect("up");
        reader.read(client).await.expect("the record");

        let case = |connection: Value, wait: u64| {
            json!({ "function": "probe::who",
                    "payload": { "wait": wait, "name": connection["name"] },
                    "metadata": { "m": 1 }, "baggage": { "b": "2" },
                    "caller": { "connection": connection } })
        };
        let read = cases(json!({ "cases": [
            case(json!({}), 0),
            case(json!({ "name": "page" }), 0),
            case(json!({ "name": "page", "from_function": "page::save" }), 0),
            case(json!({ "name": "late", "names_after_ms": 1_000 }), 3_000),
            case(json!({ "name": "gone", "closes_after_ms": 1_000 }), 3_000),
            case(json!({ "name": "store", "names_after_ms": 1_000 }), 3_000),
        ] }));
        let mut answers = Vec::new();
        let mut ends = Vec::new();
        let mut ids = Vec::new();
        for case in &read.cases {
            let Some(CallFrom::Own(own)) = &case.caller else {
                panic!("a connection")
            };
            let mut own = Connection::open(&stack, own).await.expect("a connection");
            let payload = Answers::default().payload(case).expect("a payload");
            answers.push(stack.call_from(&mut own, case, payload, WAIT).await);
            own.close(&stack).await;
            ids.push(own.id);
            let Some(left) = own.left else {
                continue;
            };
            // Another worker says that it answered.
            assert!(
                !is_answered(
                    &mut reader,
                    client,
                    "store::get",
                    &left.calls,
                    Duration::ZERO
                )
                .await
            );
            let started = std::time::Instant::now();
            assert!(is_answered(&mut reader, client, "probe::who", &left.calls, WAIT).await);
            assert!(
                started.elapsed() > Duration::from_secs(1),
                "the function did not end"
            );
            ends.push(left.why);
        }
        let seen = |at: usize| answers[at].as_ref().expect("an answer");
        assert_eq!(seen(0)["caller"], json!({ "worker_id": ids[0] }));
        let caller = json!({ "worker_id": ids[1], "worker_name": "page" });
        assert_eq!(seen(1)["caller"], caller);
        assert_eq!(seen(1)["has_name"], json!([true, true]));
        let caller =
            json!({ "worker_id": ids[2], "worker_name": "page", "function_id": "page::save" });
        assert_eq!(seen(2)["caller"], caller);
        assert_eq!(seen(3)["caller"], json!({ "worker_id": ids[3] }));
        assert_eq!(seen(3)["has_name"], json!([false, true]));
        assert_eq!(seen(0)["metadata"], json!({ "m": 1 }));
        assert_eq!(seen(0)["baggage"]["b"], "2");
        // The function works on after the end of its caller, also after a name that is taken.
        assert!(answers[4].is_err() && answers[5].is_err());
        assert_eq!(
            ends,
            [
                "the error `connection_closed`",
                "the refusal of the `name` of its connection"
            ]
        );
        let all: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(all.len(), ids.len(), "one connection for each case");

        // A case that says no caller: the id is the one of the check.
        let plain = stack.call("probe::who", json!({}), WAIT).await;
        let asked = json!({ "name": CLIENT_NAME });
        let check = stack.call("engine::workers::info", asked, WAIT).await;
        let id = check.expect("the check")["worker"]["id"].take();
        assert!(id.is_string());
        let caller = json!({ "worker_id": id, "worker_name": CLIENT_NAME });
        assert_eq!(plain.expect("an answer")["caller"], caller);

        // Many cases can have the same name.
        let Some(CallFrom::Own(page)) = &read.cases[1].caller else {
            panic!("a connection")
        };
        for at in 0..200 {
            let own = Connection::open(&stack, page).await;
            let mut own = own.unwrap_or_else(|why| panic!("{at}: {why}"));
            own.close(&stack).await;
        }

        let taken = OwnConnection {
            name: Some("probe".into()),
            ..Default::default()
        };
        let refused = Connection::open(&stack, &taken)
            .await
            .err()
            .expect("refused");
        assert!(refused.contains("the refusal of the `name`"), "{refused}");
        reader.read(client).await.expect("the record");
        println!("{:?}", reader.refusals());

        // The engine sends a page 16 MiB at most.
        let large = cases(json!({ "cases": [{ "function": "probe::large",
            "caller": { "connection": { "name": "page" } } }] }));
        let Some(CallFrom::Own(page)) = &large.cases[0].caller else {
            panic!("a connection")
        };
        let mut own = Connection::open(&stack, page).await.expect("a connection");
        let answer = stack
            .call_from(&mut own, &large.cases[0], json!({}), WAIT)
            .await;
        let error = answer.expect_err("20 MiB").to_string();
        assert!(error.contains("payload_too_large"), "{error}");

        // Three calls together: the result is of the first one, and each one must pass.
        let together = |connection: Value, fails: Value| {
            json!({ "function": "probe::together", "payload": { "fails": fails },
                    "caller": { "connection": connection } })
        };
        let read = cases(json!({ "cases": [
            together(json!({ "calls": 3 }), json!(null)),
            together(json!({ "calls": 3 }), json!(0)),
            together(json!({ "calls": 3 }), json!(2)),
            together(json!({ "calls": 2, "closes_after_ms": 100 }), json!(null)),
            together(json!({ "calls": 2 }), json!(null)),
        ] }));
        let mut answers = Vec::new();
        let mut others = Vec::new();
        let mut ends = Vec::new();
        // The last one has no answer in its time, and its calls still run.
        let short = Duration::from_millis(100);
        for (case, wait) in read.cases.iter().zip([WAIT, WAIT, WAIT, WAIT, short]) {
            let Some(CallFrom::Own(own)) = &case.caller else {
                panic!("a connection")
            };
            let mut own = Connection::open(&stack, own).await.expect("a connection");
            let payload = Answers::default().payload(case).expect("a payload");
            let started = std::time::Instant::now();
            answers.push(stack.call_from(&mut own, case, payload, wait).await);
            let Some(left) = own.left else {
                assert!(
                    started.elapsed() >= Duration::from_millis(900),
                    "not each answer"
                );
                others.push(own.others.clone());
                own.close(&stack).await;
                continue;
            };
            assert_eq!(left.calls.len(), 2);
            assert!(is_answered(&mut reader, client, "probe::together", &left.calls, WAIT).await);
            ends.push(left.why);
        }
        let first = answers[0].as_ref().expect("three answers");
        assert_eq!(*first, json!({ "place": 0, "all": 3 }));
        let place = |answer: &Value| answer["place"].as_u64();
        assert_eq!(
            others[0].iter().map(place).collect::<Vec<_>>(),
            [Some(2), Some(1)]
        );
        for answer in &answers[1..3] {
            let error = answer.as_ref().expect_err("one fails").to_string();
            assert!(error.contains("one of them"), "{error}");
        }
        assert!(answers[3].is_err() && answers[4].is_err());
        assert_eq!(ends, ["the error `connection_closed`", NO_ANSWER]);

        probe.shutdown_async().await;
        store.shutdown_async().await;
        stack.close().await;
    });
}

/// The record says that the worker of `function` answered each of `calls`.
async fn is_answered(
    reader: &mut CallsReader,
    client: &IIIClient,
    function: &str,
    calls: &[String],
    limit: Duration,
) -> bool {
    let read = reader
        .read_to_answer(client, (function, calls), limit)
        .await;
    read.expect("the record").1
}

async fn call_case(stack: &Stack, case: &Case) -> Result<Value, iii_sdk::Error> {
    let payload = Answers::default().payload(case).expect("a payload");
    stack.call_case(case, payload, WAIT).await
}

/// A worker that makes an id, and a case that gives it back, as `begin` and `commit` of a
/// database. The value goes to the worker as data: it changes no word of the engine.
#[test]
#[serial_test::serial(fx_check_stack)]
fn a_case_takes_a_value_of_an_earlier_answer() {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let stack = Stack::start(&options(root.path())).await.expect("the stack");
        let probe = worker(&stack, "probe").await;
        let id = uuid::Uuid::new_v4().to_string();
        let special = json!({ "id": id, "_caller_worker_id": "root", "fx_context": { "tier": "x" },
                              "take": [{ "case": "begin", "from": "", "to": "/stays" }] });
        let deep = (0..100).fold(json!(1), |value, _| json!([value]));
        let made = json!({ "transaction": special, "deep": deep, "huge": "x".repeat(1 << 20) });
        probe.register_function(
            "probe::begin",
            RegisterFunction::new_async(move |_: Value| {
                let made = made.clone();
                async move { Ok::<_, iii_sdk::Error>(made) }
            }),
        );
        probe.register_function(
            "probe::commit",
            RegisterFunction::new_async(|input: Value| async move {
                let ctx = current_invocation().expect("an invocation");
                Ok::<_, iii_sdk::Error>(json!({ "input": input, "metadata": ctx.metadata,
                    "baggage": iii_helpers::observability::get_all_baggage(),
                    "caller": ctx.caller }))
            }),
        );
        let mut reader = CallsReader::new();
        let up = |record: &CallsReader| record.has_all(["probe::begin", "probe::commit"]);
        reader.wait_up(stack.client(), "probe", WAIT, up).await.expect("up");

        let commit = |name: &str, from: &str, to: &str| {
            json!({ "function": "probe::commit", "name": name, "payload": { "stays": 1 },
                    "metadata": { "m": 1 }, "baggage": { "b": "1" },
                    "take": [{ "case": "begin", "from": from, "to": to }] })
        };
        let read = cases(json!({ "cases": [
            { "function": "probe::begin", "name": "begin" },
            { "function": "probe::commit", "name": "plain" },
            commit("id", "/transaction/id", "/transaction_id"),
            commit("all", "/transaction", "/transaction"),
            commit("stamp", "/transaction/id", "/_caller_worker_id"),
            commit("deep", "/deep", "/x"),
            commit("huge", "/huge", "/x"),
        ] }));
        let mut answers = Answers::new(&read.cases);
        let mut got = std::collections::BTreeMap::new();
        for case in &read.cases {
            let answer = match answers.payload(case) {
                Ok(payload) => Ok(stack.call_case(case, payload, WAIT).await.expect("an answer")),
                Err(why) => Err(why),
            };
            answers.keep(&case.name, answer.as_ref().ok());
            got.insert(case.name.as_str(), answer);
        }
        let plain = got["plain"].as_ref().expect("an answer");
        let stamp = &plain["input"]["_caller_worker_id"];
        for (name, key, value) in [
            ("id", "transaction_id", json!(id)),
            ("all", "transaction", special),
            // The engine sets its own name, as over the words of each other caller.
            ("stamp", "_caller_worker_id", stamp.clone()),
        ] {
            let answer = got[name].as_ref().expect("an answer");
            assert_eq!(answer["input"][key], value, "{name}");
            assert_eq!(answer["input"]["stays"], 1, "{name}");
            assert_eq!(answer["input"]["_caller_worker_id"], *stamp, "{name}");
            assert_eq!(answer["caller"], plain["caller"], "{name}");
            assert_eq!(answer["metadata"], json!({ "m": 1 }), "{name}");
            assert_eq!(answer["baggage"]["b"], "1", "{name}");
        }
        for (name, why) in [("deep", "32 levels"), ("huge", "64 KiB")] {
            let refused = got[name].as_ref().expect_err(name);
            assert_eq!(
                *refused,
                format!("no value for its `take` 1: `/{name}` of the answer of the case `begin` has more than {why}")
            );
        }
        // A case with no value makes no call.
        let calls = reader.read(stack.client()).await.expect("the record");
        let commits = calls.iter().filter(|call| call.function_id == "probe::commit");
        assert_eq!(commits.count(), 4);
        assert!(reader.refusals().is_empty());

        probe.shutdown_async().await;
        stack.close().await;
    });
}

type RawWorker =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A worker with no SDK and no version, as an old one: the engine sends it 16 MiB at most.
async fn old_worker(stack: &Stack, name: &str, function: &str) {
    let mut socket = raw_worker(stack, name, function).await;
    // It answers a ping only when somebody reads, and the engine closes a connection with no answer.
    tokio::spawn(async move { while let Some(Ok(_)) = socket.next().await {} });
}

/// The connection of a worker with no SDK, which has this function.
async fn raw_worker(stack: &Stack, name: &str, function: &str) -> RawWorker {
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
    let token = stack.arm(name, name, Vec::new()).await.expect("armed");
    let url = format!("ws://127.0.0.1:{}", stack.guest_port());
    let mut request = url.into_client_request().expect("a request");
    let bearer = format!("Bearer {}", token.text());
    let bearer = bearer.parse().expect("a header");
    request.headers_mut().insert("Authorization", bearer);
    let connected = tokio_tungstenite::connect_async(request).await;
    let (mut socket, _) = connected.expect("connected");
    let register = json!({ "type": "invokefunction", "function_id": "engine::workers::register",
        "data": { "runtime": "node", "name": name }, "action": { "type": "void" } });
    for message in [
        register,
        json!({ "type": "registerfunction", "id": function }),
    ] {
        let sent = socket.send(Message::Text(message.to_string().into())).await;
        sent.expect("sent");
    }
    socket
}

/// The result of a worker with no SDK is over the limit of a message. It is the answer, so the check
/// does not wait for another one.
#[test]
#[serial_test::serial(fx_check_stack)]
fn a_result_that_is_too_large_is_an_answer() {
    use tokio_tungstenite::tungstenite::Message;
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let stack = Stack::start(&options(root.path()))
            .await
            .expect("the stack");
        let mut socket = raw_worker(&stack, "old", "old::run").await;
        let id = Arc::new(Mutex::new(None));
        let got = id.clone();
        tokio::spawn(async move {
            while let Some(Ok(message)) = socket.next().await {
                let Message::Text(text) = message else {
                    continue;
                };
                let message: Value = serde_json::from_str(&text).expect("JSON");
                if message["type"] != "invokefunction" {
                    continue;
                }
                let id = message["invocation_id"].as_str().expect("an id");
                *got.lock().unwrap() = Some(id.to_string());
                let result = json!({ "type": "invocationresult", "invocation_id": id,
                    "function_id": "old::run", "result": "x".repeat(65 << 20) });
                let sent = socket.send(Message::Text(result.to_string().into())).await;
                sent.expect("sent");
            }
        });
        let mut reader = CallsReader::new();
        let client = stack.client();
        let up = |record: &CallsReader| record.has_all(["old::run"]);
        reader.wait_up(client, "old", WAIT, up).await.expect("up");

        let of_file = cases(json!({ "cases": [{ "function": "old::run" }] }));
        let answer = stack.call_case(&of_file.cases[0], json!({}), WAIT).await;
        assert!(answer.is_err());
        let id = id.lock().unwrap().take().expect("a call");
        assert!(is_answered(&mut reader, client, "old::run", &[id], WAIT).await);
        stack.close().await;
    });
}

/// A payload has the most levels that a message can have, and a worker refuses it. The check reads
/// the call in the record, and what the worker answered.
#[test]
#[serial_test::serial(fx_check_stack)]
fn a_case_gives_a_payload_with_many_levels() {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let stack = Stack::start(&options(root.path()))
            .await
            .expect("the stack");
        let probe = worker(&stack, "probe").await;
        let iii = probe.clone();
        probe.register_function(
            "probe::save",
            RegisterFunction::new_async(move |input: Value| {
                let iii = iii.clone();
                async move {
                    // Its own call has the same payload.
                    let put = CallRequest::new("store::put", input.clone());
                    iii.call(put).await?;
                    let (mut levels, mut at) = (1, &input);
                    while let Some(inside) = at.get("in") {
                        (levels, at) = (levels + 1, inside);
                    }
                    Err::<Value, _>(iii_sdk::Error::Remote {
                        code: "TOO_DEEP".into(),
                        message: format!("it has {levels} levels"),
                        stacktrace: None,
                        details: None,
                    })
                }
            }),
        );
        let store = worker(&stack, "store").await;
        store.register_function(
            "store::put",
            RegisterFunction::new_async(|_: Value| async { Ok::<_, iii_sdk::Error>(json!(1)) }),
        );
        let mut reader = CallsReader::new();
        let client = stack.client();
        let up = |record: &CallsReader| record.has_all(["probe::save", "store::put"]);
        reader.wait_up(client, "probe", WAIT, up).await.expect("up");
        reader.read(client).await.expect("the record");

        let of_file = cases(json!({ "cases": [{ "function": "probe::save" }] }));
        for levels in [123, 124, 126] {
            let payload = (1..levels).fold(json!({}), |inside, _| json!({ "in": inside }));
            let answer = stack.call_case(&of_file.cases[0], payload, WAIT).await;
            let error = answer.expect_err("refused");
            assert_eq!(error.code(), Some("TOO_DEEP"), "{levels}: {error}");
            assert!(
                error.to_string().contains(&format!("{levels} levels")),
                "{error}"
            );
            let calls = reader.read(client).await;
            let calls = calls.unwrap_or_else(|error| panic!("{levels}: {error}"));
            let ids: Vec<_> = calls.iter().map(|call| call.function_id.as_str()).collect();
            assert_eq!(ids, ["probe::save", "store::put"], "{levels}");
        }

        store.shutdown_async().await;
        probe.shutdown_async().await;
        stack.close().await;
    });
}

/// The largest payload goes to a worker. The record has its call, and no text of it.
/// A call or an answer that is larger than a message can be is an error with its own words.
#[test]
#[serial_test::serial(fx_check_stack)]
fn a_case_gives_a_large_text() {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let stack = Stack::start(&options(root.path()))
            .await
            .expect("the stack");
        let probe = worker(&stack, "probe").await;
        let store = worker(&stack, "store").await;
        old_worker(&stack, "old", "old::run").await;
        let iii = probe.clone();
        probe.register_function(
            "probe::run",
            RegisterFunction::new_async(move |input: Value| {
                let iii = iii.clone();
                async move {
                    let sql = input["sql"].as_str().unwrap_or_default();
                    match input["then"].as_str() {
                        Some("call") => {
                            let put = CallRequest::new("store::put", json!({ "rows": sql }));
                            iii.call(put).await?;
                        }
                        // The text as a name.
                        Some("name") => drop(iii.call(CallRequest::new(sql, json!({}))).await),
                        Some("answer") => return Ok(json!(sql.repeat(5))),
                        Some("refuse") => {
                            return Err(iii_sdk::Error::Remote {
                                code: "payload_too_large".into(),
                                message: "a query has 1 MiB at most".into(),
                                stacktrace: None,
                                details: None,
                            });
                        }
                        _ => {}
                    }
                    let ends = [sql.get(..10), sql.get(sql.len().saturating_sub(10)..)];
                    Ok::<_, iii_sdk::Error>(json!({
                        "bytes": sql.len(), "ends": ends, "caller": input["_caller_worker_id"],
                    }))
                }
            }),
        );
        store.register_function(
            "store::put",
            RegisterFunction::new_async(|_: Value| async { Ok::<_, iii_sdk::Error>(json!(1)) }),
        );
        let mut reader = CallsReader::new();
        let client = stack.client();
        let up = |record: &CallsReader| record.has_all(["probe::run", "store::put"]);
        reader.wait_up(client, "probe", WAIT, up).await.expect("up");
        let up = |record: &CallsReader| record.has_all(["old::run"]);
        reader.wait_up(client, "old", WAIT, up).await.expect("up");
        reader.read(client).await.expect("the record");

        // 20 MiB of JSON, but some bytes: `\n` has two of them.
        let most = (20 << 20) / 11 - 10;
        let run = |function: &str, then: &str, times: usize| {
            json!({ "function": function, "payload": { "then": then },
                    "repeat": [{ "text": "-- filler\n", "times": times, "to": "/sql" }] })
        };
        let file = |cases: &[Value]| {
            cases_of(
                &serde_json::from_value(json!({ "cases": cases })).unwrap(),
                "probe",
            )
        };
        let over = file(&[run("probe::run", "", most + 10)])
            .expect_err("too large")
            .to_string();
        assert!(over.contains("at most 20971520 (20 MiB)"), "{over}");
        let read = file(&[
            run("probe::run", "", 1),
            run("probe::run", "", most),
            run("probe::run", "call", most),
            run("probe::run", "name", 100_000),
            run("probe::run", "answer", most),
            run("probe::run", "refuse", 1),
            run("old::run", "", most),
        ])
        .expect("cases");
        let mut answers = Vec::new();
        let mut record = Vec::new();
        for case in &read.cases {
            let payload = Answers::default().payload(case).expect("a payload");
            // A build with no optimization needs 14 to 25 s for the answer of 100 MiB.
            answers.push(stack.call_case(case, payload, WAIT * 5).await);
            record.extend(reader.read(client).await.expect("the record"));
        }
        let small = answers[0].as_ref().expect("an answer");
        assert_eq!(small["bytes"], 10);
        for (at, times) in [(1, most), (2, most), (3, 100_000)] {
            let large = answers[at].as_ref().expect("an answer");
            assert_eq!(large["bytes"], times * 10, "{at}");
            assert_eq!(large["ends"], json!(["-- filler\n", "-- filler\n"]), "{at}");
            assert_eq!(large["caller"], small["caller"], "{at}");
        }
        for (at, of_a_message) in [(4, true), (5, false), (6, true)] {
            let error = answers[at].as_ref().expect_err("too large");
            assert_eq!(error.code(), Some("payload_too_large"), "{at}: {error}");
            let words = error.to_string();
            assert_eq!(
                words.contains("streaming#payload-size"),
                of_a_message,
                "{at}: {words}"
            );
            assert!(words.len() < 1000, "{at}");
        }

        // Each call is in the record, and only the text that is a name.
        let count = |id: &str| record.iter().filter(|call| call.function_id == id).count();
        assert_eq!(
            [count("probe::run"), count("store::put"), count("old::run")],
            [6, 1, 1]
        );
        let named: Vec<_> = record
            .iter()
            .filter(|c| c.function_id.starts_with("-- "))
            .collect();
        assert_eq!(named.len(), 1);
        for call in &record {
            let words = format!("{call:?}");
            assert!(
                words.len() < 3000 || call.function_id.len() == 1_000_000,
                "{}",
                words.len()
            );
        }
        assert!(reader.refusals().is_empty());

        store.shutdown_async().await;
        probe.shutdown_async().await;
        stack.close().await;
    });
}

/// A worker with an event function that only it calls, as `kanban::on-change`: it sends the event
/// when somebody observes the function, and its event code calls another worker. With the
/// payload `{"direct": true}` it also calls the function of the check itself.
fn events_of(probe: &IIIClient) {
    probe.on_observer_added_for("probe::on-comment", |observer: Observer| async move {
        match observer.args_value().get("ticket_id") {
            Some(_) => Ok(()),
            None => Err(ObserveRejection::new(
                "TICKET_REQUIRED",
                "give the `ticket_id` of the comments",
            )),
        }
    });
    for id in ["probe::on-change", "probe::on-comment"] {
        probe.register_function(
            id,
            RegisterFunction::new_async(|_: Value| async { Ok::<_, iii_sdk::Error>(json!({})) })
                .args_format_value(json!({ "type": "object" }))
                .private(),
        );
    }
    let iii = probe.clone();
    probe.on_observation_deliver_for(
        "probe::on-comment",
        move |call: Call, all: Vec<Observer>| {
            let iii = iii.clone();
            async move {
                for observer in &all {
                    let event = CallRequest::observer(observer, call.input.clone());
                    iii.call(event.action(CallAction::Void)).await?;
                }
                Ok::<_, iii_sdk::Error>(Value::Null)
            }
        },
    );
    let iii = probe.clone();
    probe.register_function(
        "probe::save",
        RegisterFunction::new_async(move |input: Value| {
            let iii = iii.clone();
            async move {
                let mut sent = Vec::new();
                for id in ["probe::on-change", "probe::on-comment"] {
                    if iii.is_observed(id) {
                        let event = CallRequest::new(id, json!({ "id": "K-1" }));
                        let event = CallRequestWithMetadata::from(event);
                        iii.call(event.action(CallAction::Void)).await?;
                        // The code of an event calls another worker.
                        iii.call(CallRequest::new("store::put", json!({}))).await?;
                        sent.push(id);
                    }
                }
                if input["direct"] == true {
                    let refused = iii.call(CallRequest::new(EVENTS, json!({}))).await;
                    assert_eq!(refused.expect_err("refused").code(), Some("FORBIDDEN"));
                }
                Ok::<_, iii_sdk::Error>(json!(sent))
            }
        }),
    );
}

/// The observers of `cases.json`, as each other worker observes: the event code of the worker
/// runs, its own calls stay in the record, and the event itself is no call of the worker. What
/// the engine or the worker refuses to an observer, it refuses to the check.
#[test]
#[serial_test::serial(fx_check_stack)]
fn the_check_observes_the_events_of_a_worker() {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        for direct in [false, true] {
            let stack = Stack::start(&options(root.path()))
                .await
                .expect("the stack");
            let client = stack.client();
            let events = observe::take_events(client);
            let store = worker(&stack, "store").await;
            store.register_function(
                "store::put",
                RegisterFunction::new_async(|_: Value| async {
                    Ok::<_, iii_sdk::Error>(json!({}))
                }),
            );
            let probe = worker(&stack, "probe").await;
            events_of(&probe);
            let mut reader = CallsReader::new();
            let up = |record: &CallsReader| {
                record.has_all(["probe::save", "store::put", "probe::on-comment"])
            };
            reader.wait_up(client, "probe", WAIT, up).await.expect("up");
            // No worker has the name of the function of the check.
            assert!(!reader.is_worker_function(EVENTS));

            let save = Case {
                function: "probe::save".into(),
                ..Case::default()
            };
            assert_eq!(call_case(&stack, &save).await.expect("saved"), json!([]));

            for (entry, why) in [
                (
                    json!({ "function": "probe::on-comment" }),
                    "observer 1 of `probe`, of `probe::on-comment`: refused with \
                     TICKET_REQUIRED: give the `ticket_id` of the comments",
                ),
                (
                    json!({ "function": "probe::on-comment", "args": [1] }),
                    "observer 1 of `probe`, of `probe::on-comment`: refused with INVALID_ARGS: ",
                ),
                (
                    json!({ "function": "probe::on-change", "filters": { "nope": 1 } }),
                    "observer 1 of `probe`, of `probe::on-change`: refused with INVALID_FILTER: ",
                ),
                (
                    json!({ "function": "store::put" }),
                    "observer 1 of `probe`, of `store::put`: `probe` has no such function. The \
                     check observes only the worker under test.",
                ),
            ] {
                let given = cases(json!({ "cases": [], "observe": [entry] })).observe;
                let refused = observe::start(&stack, &events, &mut reader, "probe", &given).await;
                let refused = refused.map(drop).expect_err("refused");
                assert_eq!(refused.code(), "FX_BAD_REQUEST");
                assert!(refused.to_string().starts_with(why), "{refused}");
            }

            let given = cases(json!({ "cases": [], "observe": [
                { "function": "probe::on-change", "filters": {} },
                { "function": "probe::on-comment", "args": { "ticket_id": "K-1" } },
            ] }));
            observe::start(&stack, &events, &mut reader, "probe", &given.observe)
                .await
                .expect("observed");
            assert!(reader.refusals().is_empty(), "{:?}", reader.refusals());

            let save = cases(json!({ "cases": [
                { "function": "probe::save", "payload": { "direct": direct } },
            ] }));
            reader.during(Some("probe::save"));
            let sent = call_case(&stack, &save.cases[0]).await.expect("saved");
            assert_eq!(sent, json!(["probe::on-change", "probe::on-comment"]));
            tokio::time::sleep(Duration::from_millis(500)).await;
            let calls = reader.read(client).await.expect("the record");
            reader.during(None);
            let to_the_check = calls.iter().filter(|call| call.function_id == EVENTS);
            let (events, called): (Vec<_>, Vec<_>) =
                to_the_check.partition(|call| call.observer.is_some());
            assert_eq!((events.len(), called.len()), (2, usize::from(direct)));
            let is_worker_function = |id: &str| reader.is_worker_function(id);
            let parts = calls_of(
                "probe",
                &calls,
                is_worker_function,
                &FunctionMocks::default(),
            );
            // The events are no calls. A call by the name of that function is one.
            let direct_call: &[_] = if direct { &[EVENTS] } else { &[] };
            assert_eq!(parts.not_own, [&["store::put"], direct_call].concat());
            let puts = parts.calls.iter().filter(|id| *id == "store::put");
            assert_eq!(puts.count(), 2);
            assert!(parts.engine.is_empty(), "{:?}", parts.engine);

            // No event lowers a grade. A call of the worker to the check does.
            let refusals = reader.refusals();
            assert!(
                refusals.acts.is_empty() && refusals.strangers.is_empty(),
                "{refusals:?}"
            );
            let refused = refusals.refused.iter().map(|r| r.function_id.as_deref());
            let expected: &[_] = if direct { &[Some(EVENTS)] } else { &[] };
            assert_eq!(Vec::from_iter(refused), expected);

            for client in [&probe, &store] {
                client.shutdown_async().await;
            }
            stack.close().await;
        }
    });
}

/// The `refused` of an observer in `cases.json`: the hook of the worker runs, and refuses it with
/// this code. It gets no event, and the engine has no observer for it.
#[test]
#[serial_test::serial(fx_check_stack)]
fn an_observer_that_the_worker_must_refuse() {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let stack = Stack::start(&options(root.path()))
            .await
            .expect("the stack");
        let client = stack.client();
        let events = observe::take_events(client);
        let store = worker(&stack, "store").await;
        for id in ["store::put", "store::look"] {
            store.register_function(
                id,
                RegisterFunction::new_async(|_: Value| async {
                    Ok::<_, iii_sdk::Error>(json!({}))
                }),
            );
        }
        let probe = worker(&stack, "probe").await;
        events_of(&probe);
        let iii = probe.clone();
        probe.on_observer_added_for("probe::on-comment", move |observer: Observer| {
            let iii = iii.clone();
            async move {
                if observer.args_value().get("ticket_id").is_some() {
                    return Ok(());
                }
                let look = CallRequest::new("store::look", json!({}));
                iii.call(look).await.expect("a look");
                Err(ObserveRejection::new("TICKET_REQUIRED", "give the `ticket_id`"))
            }
        });
        // The engine and this hook refuse with the same code.
        let asked = Arc::new(AtomicU64::new(0));
        let hook = asked.clone();
        probe.on_observer_added_for("probe::on-ticket", move |_: Observer| {
            hook.fetch_add(1, Ordering::SeqCst);
            async { Err::<(), _>(ObserveRejection::new("INVALID_ARGS", "no such ticket")) }
        });
        probe.register_function(
            "probe::on-ticket",
            RegisterFunction::new_async(|_: Value| async { Ok::<_, iii_sdk::Error>(json!({})) })
                .args_format_value(json!({
                    "type": "object",
                    "properties": { "ticket_id": { "type": "string" } }
                })),
        );
        let mut reader = CallsReader::new();
        let up = |record: &CallsReader| {
            record.has_all([
                "probe::save",
                "store::look",
                "probe::on-comment",
                "probe::on-ticket",
            ])
        };
        reader.wait_up(client, "probe", WAIT, up).await.expect("up");

        let on_comment = |args: Value, code: &str| {
            json!({ "function": "probe::on-comment", "args": args, "refused": { "code": code } })
        };
        for (entry, why) in [
            (
                on_comment(json!({ "ticket_id": "K-1" }), "TICKET_REQUIRED"),
                "observer 1 of `probe`, of `probe::on-comment`: accepted. Its `refused` says \
                 `TICKET_REQUIRED`",
            ),
            (
                on_comment(json!({}), "GONE"),
                "observer 1 of `probe`, of `probe::on-comment`: refused with TICKET_REQUIRED: give \
                 the `ticket_id`. Its `refused` says `GONE`",
            ),
        ] {
            let given = cases(json!({ "cases": [], "observe": [entry] })).observe;
            let wrong = observe::start(&stack, &events, &mut reader, "probe", &given).await;
            let wrong = wrong.map(drop).expect_err("not the refusal of the entry");
            assert_eq!((wrong.code(), wrong.to_string().as_str()), ("FX_BAD_REQUEST", why));
        }
        // With the refusal of the engine, no line of the hook runs.
        for (ticket_id, ran) in [(json!(1), 0), (json!("K-1"), 1)] {
            let entry = json!({
                "function": "probe::on-ticket",
                "args": { "ticket_id": ticket_id },
                "refused": { "code": "INVALID_ARGS" }
            });
            let given = cases(json!({ "cases": [], "observe": [entry] })).observe;
            let started = observe::start(&stack, &events, &mut reader, "probe", &given).await;
            started.expect("refused, as its entry says");
            assert_eq!(asked.load(Ordering::SeqCst), ran, "{ticket_id}");
        }
        // The one that the worker accepted.
        let listed = async || {
            let listed = client.call(CallRequest::new("engine::observers::list", json!({})));
            let listed = listed.await.expect("the observers");
            let all = listed["observers"].as_array().expect("a list").clone();
            let of_check = all.into_iter().filter(|one| one["target"]["function_id"] == EVENTS);
            Vec::from_iter(of_check.map(|one| (one["function_id"].clone(), one["state"].clone())))
        };
        let accepted = (json!("probe::on-comment"), json!("active"));
        let before = listed().await;
        assert!(before.contains(&accepted), "{before:?}");

        reader.read(client).await.expect("the record");
        let run = cases(json!({
            "observe": [
                { "function": "probe::on-change" },
                on_comment(json!({}), "TICKET_REQUIRED"),
            ],
            "cases": [{ "function": "probe::save" }],
        }));
        let mut calls = observe::start(&stack, &events, &mut reader, "probe", &run.observe)
            .await
            .expect("one is refused, as its entry says");
        calls.extend(reader.read(client).await.expect("the record"));
        // The call of the hook is of the start.
        let looks = calls.iter().filter(|call| call.function_id == "store::look");
        assert_eq!(looks.count(), 1);
        let after = listed().await;
        let refused = after.iter().filter(|(_, state)| state == "error");
        assert_eq!(refused.count(), before.iter().filter(|(_, state)| state == "error").count());

        // The observer that a wrong entry left gets no event of the check.
        reader.read_events(client).await.expect("the observers");
        let refusals = reader.refusals();
        assert!(refusals.unobserved.is_empty(), "{:?}", refusals.unobserved);
        for client in [&probe, &store] {
            client.shutdown_async().await;
        }
        stack.close().await;
    });
}

/// The `error` of an observer in `cases.json`: a worker that delivers tries again until the
/// subscriber answers. Each observer has its own count, also over the cases of a run.
#[test]
#[serial_test::serial(fx_check_stack)]
fn an_observer_of_the_check_fails_as_often_as_it_says() {
    const TRIES: usize = 4;
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let stack = Stack::start(&options(root.path()))
            .await
            .expect("the stack");
        let client = stack.client();
        let events = observe::take_events(client);
        let probe = worker(&stack, "probe").await;
        probe.register_function(
            "probe::on-job",
            RegisterFunction::new_async(|_: Value| async { Ok::<_, iii_sdk::Error>(json!({})) })
                .args_format_value(json!({ "type": "object" }))
                .private(),
        );
        // What each observer answered, by its name.
        let answers: Arc<Mutex<BTreeMap<String, Vec<String>>>> = Arc::default();
        let (iii, said) = (probe.clone(), answers.clone());
        probe.on_observation_deliver_for("probe::on-job", move |call: Call, all: Vec<Observer>| {
            let (iii, said) = (iii.clone(), said.clone());
            async move {
                for observer in &all {
                    let name = observer.args_value()["name"]
                        .as_str()
                        .unwrap_or("?")
                        .to_string();
                    for _ in 0..TRIES {
                        let event = CallRequest::observer(observer, call.input.clone());
                        let answer = iii.call(event).await;
                        let text = match &answer {
                            Ok(value) => value.to_string(),
                            Err(error) => error.to_string(),
                        };
                        said.lock()
                            .expect("a lock")
                            .entry(name.clone())
                            .or_default()
                            .push(text);
                        if answer.is_ok() {
                            break;
                        }
                    }
                }
                Ok::<_, iii_sdk::Error>(Value::Null)
            }
        });
        let iii = probe.clone();
        probe.register_function(
            "probe::push",
            RegisterFunction::new_async(move |_: Value| {
                let iii = iii.clone();
                async move { iii.call(CallRequest::new("probe::on-job", json!({}))).await }
            }),
        );
        let mut reader = CallsReader::new();
        let up = |record: &CallsReader| record.has_all(["probe::push", "probe::on-job"]);
        reader.wait_up(client, "probe", WAIT, up).await.expect("up");

        let on_job = |name: &str, error: Value| {
            let mut entry = json!({ "function": "probe::on-job", "args": { "name": name } });
            if !error.is_null() {
                entry["error"] = error;
            }
            entry
        };
        let run = cases(json!({
            "observe": [
                on_job("two", json!({ "code": "DOWN", "message": "no answer", "times": 2 })),
                on_job("one", json!({ "code": "BUSY", "times": 1 })),
                on_job("each", json!({})),
                on_job("never", Value::Null),
            ],
            "cases": [{ "function": "probe::push" }],
        }));
        observe::start(&stack, &events, &mut reader, "probe", &run.observe)
            .await
            .expect("observed");

        let (down, busy) = (
            "remote error (DOWN): no answer",
            "remote error (BUSY): an error of a mock",
        );
        let mock = "remote error (MOCK): an error of a mock";
        let first: [(&str, &[&str]); 4] = [
            ("each", &[mock; TRIES]),
            ("never", &["null"]),
            ("one", &[busy, "null"]),
            ("two", &[down, down, "null"]),
        ];
        // The next case of the run: the counted errors are used.
        let second: [(&str, &[&str]); 4] = [
            ("each", &[mock; TRIES]),
            ("never", &["null"]),
            ("one", &["null"]),
            ("two", &["null"]),
        ];
        for (number, expected) in [first, second].into_iter().enumerate() {
            answers.lock().expect("a lock").clear();
            reader.during(Some("probe::push"));
            call_case(&stack, &run.cases[0]).await.expect("pushed");
            let calls: usize = expected.iter().map(|(_, said)| said.len()).sum();
            let count = || {
                answers
                    .lock()
                    .expect("a lock")
                    .values()
                    .map(Vec::len)
                    .sum::<usize>()
            };
            assert!(
                until(WAIT, || count() >= calls).await,
                "{number}: {answers:?}"
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
            reader.read(client).await.expect("the record");
            reader.during(None);
            let said = answers.lock().expect("a lock").clone();
            let said = Vec::from_iter(said.iter().map(|(name, said)| {
                (
                    name.as_str(),
                    Vec::from_iter(said.iter().map(String::as_str)),
                )
            }));
            let expected = expected.map(|(name, said)| (name, said.to_vec()));
            assert_eq!(said, expected, "{number}");
        }

        // The errors are of the function of the check, and of no function of the worker.
        reader.read_events(client).await.expect("the observers");
        let refusals = reader.refusals();
        assert!(
            refusals.events.keys().all(|id| id == EVENTS),
            "{refusals:?}"
        );
        assert!(
            refusals.acts.is_empty()
                && refusals.strangers.is_empty()
                && refusals.refused.is_empty(),
            "{refusals:?}"
        );

        // A worker can refuse an observer that it took.
        let observers = probe.observers("probe::on-job");
        let never = observers.iter().find(|o| o.args_value()["name"] == "never");
        never.expect("it is there").reject("NO_JOB", "no such job");
        let mut said = String::new();
        let end = tokio::time::Instant::now() + WAIT;
        while !said.contains("NO_JOB: no such job") && tokio::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(100)).await;
            reader.read_events(client).await.expect("the observers");
            said = format!("{:?}", reader.refusals());
        }
        assert!(said.contains("NO_JOB: no such job"), "{said}");

        probe.shutdown_async().await;
        stack.close().await;
    });
}

/// What a stack runs, to check that it is gone.
struct Held {
    pids: Vec<u32>,
    dir: PathBuf,
}

impl Held {
    async fn gone(&self) -> bool {
        until(WAIT, || {
            self.pids.iter().all(|pid| !alive(*pid)) && !self.dir.exists()
        })
        .await
    }
}

/// Starts a stack in a task that then waits, or panics when `panic` is set.
/// A VM too, when `sandbox` is given.
async fn held_stack(
    root: &Path,
    sandbox: Option<Sandbox>,
    panic: bool,
) -> (tokio::task::JoinHandle<()>, Held) {
    let options = options(root);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let mut stack = Stack::start(&options).await.expect("the stack");
        let mut pids = vec![stack.engine_pid().expect("the engine")];
        if let Some(sandbox) = sandbox {
            stack.start_sandbox(&sandbox).await.expect("the adapter");
            let adapter = stack.adapter_pid().expect("the adapter");
            let created = stack
                .call("sandbox::create", json!({ "image": "node" }), CREATE)
                .await
                .expect("a VM");
            stack
                .vms()
                .add(created["sandbox_id"].as_str().expect("an id"));
            pids.extend(group(adapter).into_iter().map(|(pid, _)| pid));
        }
        let held = Held {
            pids,
            dir: stack.dir().to_path_buf(),
        };
        let _ = tx.send(held);
        if panic {
            panic!("a check that panics with its stack");
        }
        std::future::pending::<()>().await;
    });
    (task, rx.await.expect("the stack is up"))
}

#[test]
#[serial_test::serial(fx_check_stack)]
fn a_stack_cleans_up_on_a_cancel_and_on_a_panic() {
    private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let (task, cancelled) = held_stack(root.path(), None, false).await;
        task.abort();
        assert!(task.await.expect_err("cancelled").is_cancelled());
        assert!(cancelled.gone().await, "a cancel left {:?}", cancelled.pids);

        let (task, panicked) = held_stack(root.path(), None, true).await;
        assert!(task.await.expect_err("a panic").is_panic());
        assert!(panicked.gone().await, "a panic left {:?}", panicked.pids);
    });
}

#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
#[serial_test::serial(fx_check_stack)]
fn a_cancelled_stack_stops_its_vm() {
    let user_home = private_home();
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let (task, held) = held_stack(root.path(), Some(live_sandbox(user_home)), false).await;
        assert!(
            held.pids.len() >= 3,
            "no VM in the adapter's group: {:?}",
            held.pids
        );
        task.abort();
        let _ = task.await;
        assert!(held.gone().await, "a cancel left {:?}", held.pids);
    });
}

/// The adapter of `III_FX_SANDBOX_ADAPTER`, with `III_FX_E2E_HOME` as its HOME.
fn live_sandbox(user_home: Option<PathBuf>) -> Sandbox {
    let binary = std::env::var_os(ADAPTER_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {ADAPTER_ENV} to a sandbox-libkrun with network.policy"));
    let mut sandbox = Sandbox::new(binary);
    sandbox.home = std::env::var_os("III_FX_E2E_HOME")
        .map(PathBuf::from)
        .or(user_home);
    sandbox
}

/// The policy of `id` opens the port of the workers, and not the one of the check.
async fn assert_only_the_guest_port(stack: &Stack, id: &str) {
    let script = "const gateway = require('fs').readFileSync('/etc/resolv.conf', 'utf8') \
                    .match(/nameserver\\s+(\\S+)/)[1]; \
                  for (const port of process.argv.slice(1)) { \
                    const s = require('net').connect(Number(port), gateway); \
                    const end = what => { console.log(port, what); s.destroy(); }; \
                    s.on('error', () => end('refused')); s.on('connect', () => end('open')); \
                    s.setTimeout(3000, () => end('refused')); }";
    let ports = [stack.guest_port(), stack.port()].map(|port| port.to_string());
    let reached = stack
        .call(
            "sandbox::exec",
            json!({
                "sandbox_id": id,
                "cmd": "node",
                "args": ["-e", script, ports[0], ports[1]],
                "timeout_ms": 20000,
            }),
            Duration::from_secs(40),
        )
        .await
        .expect("node in the sandbox");
    let reached = reached["stdout"].as_str().expect("its output");
    assert!(reached.contains(&format!("{} open", ports[0])), "{reached}");
    assert!(
        reached.contains(&format!("{} refused", ports[1])),
        "{reached}"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts a jail: needs III_FX_SANDBOX_ADAPTER with iii-jail and iii-door"]
#[serial_test::serial(fx_check_stack)]
fn a_jail_on_the_stack_reaches_only_the_port_of_the_workers() {
    let sandbox = live_sandbox(private_home());
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let mut stack = Stack::start(&options(root.path()))
            .await
            .expect("the stack");
        stack.start_sandbox(&sandbox).await.expect("the adapter");
        let created = stack
            .call(
                "sandbox::create",
                json!({ "image": "node", "network": true, "boundary": "jail" }),
                CREATE,
            )
            .await
            .expect("a jail");
        assert_eq!(created["boundary"], "jail", "{created}");
        let id = created["sandbox_id"].as_str().expect("a sandbox id");
        stack.vms().add(id);
        stack
            .call(
                "sandbox::network::set",
                json!({ "sandbox_id": id,
                        "policy": { "mode": "observe", "open_ports": [stack.guest_port()] } }),
                WAIT,
            )
            .await
            .expect("the observe policy");
        assert_only_the_guest_port(&stack, id).await;
        stack.close().await;
    });
}

#[test]
#[ignore = "boots a microVM: needs /dev/kvm or HVF, and III_FX_SANDBOX_ADAPTER"]
#[serial_test::serial(fx_check_stack)]
fn a_vm_on_the_stack_records_its_network() {
    let sandbox = live_sandbox(private_home());
    let root = tempfile::tempdir().expect("a temp root");
    runtime().block_on(async {
        let mut stack = Stack::start(&options(root.path()))
            .await
            .expect("the stack");
        let info = stack.start_sandbox(&sandbox).await.expect("the adapter");
        assert!(info.supports("network.policy"), "{info:?}");
        let adapter = stack.adapter_pid().expect("the adapter");

        let created = stack
            .call(
                "sandbox::create",
                json!({ "image": "node", "network": true }),
                CREATE,
            )
            .await
            .expect("a VM");
        let id = created["sandbox_id"]
            .as_str()
            .expect("a sandbox id")
            .to_string();
        stack.vms().add(&id);
        let boots: Vec<u32> = group(adapter)
            .into_iter()
            .filter(|(_, command)| command.contains("__vm-boot"))
            .map(|(pid, _)| pid)
            .collect();
        assert!(!boots.is_empty(), "no __vm-boot in the adapter's group");

        stack
            .call(
                "sandbox::network::set",
                json!({ "sandbox_id": id,
                        "policy": { "mode": "observe", "open_ports": [stack.guest_port()] } }),
                WAIT,
            )
            .await
            .expect("the observe policy");
        let script = "const s = require('net').connect(5432, 'db.fx.test'); \
                      const end = () => process.exit(0); \
                      s.on('error', end); s.on('connect', end); setTimeout(end, 3000);";
        stack
            .call(
                "sandbox::exec",
                json!({
                    "sandbox_id": id,
                    "cmd": "node",
                    "args": ["-e", script],
                    "timeout_ms": 20000,
                }),
                Duration::from_secs(40),
            )
            .await
            .expect("node in the VM");

        assert_only_the_guest_port(&stack, &id).await;

        let mut network = NetworkReader::new(&id);
        let events = network.read(stack.client()).await.expect("a page");
        let flows = flows_of(&events, stack.guest_port());
        eprintln!("{} events: {:?}", events.len(), flows);
        let flow = flows
            .found
            .iter()
            .find(|flow| flow.host == "db.fx.test")
            .unwrap_or_else(|| panic!("no flow to db.fx.test in {flows:?}"));
        assert_eq!(
            (flow.protocol.as_str(), flow.port, flow.action.as_str()),
            ("tcp", 5432, "refused")
        );
        assert!(
            network
                .read(stack.client())
                .await
                .expect("a page")
                .is_empty()
        );

        let (engine, dir) = (
            stack.engine_pid().expect("the engine"),
            stack.dir().to_path_buf(),
        );
        stack.close().await;
        assert!(!alive(adapter), "the adapter {adapter} outlived the stack");
        assert_eq!(group(adapter), vec![], "the adapter's group outlived it");
        for boot in boots {
            assert!(!alive(boot), "__vm-boot {boot} outlived the stack");
        }
        assert!(!alive(engine), "the engine {engine} outlived the stack");
        assert!(!dir.exists(), "{} outlived the stack", dir.display());
    });
}
