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
    sync::OnceLock,
    time::Duration,
};

use iii_compose::fx::{
    json::Obj,
    mocks::FunctionMocks,
    refusals,
    run::Delivered,
    sealed_calls::{self, EngineCall, Own},
    stack::{
        ADAPTER_ENV, CLIENT_NAME, CallsReader, NetworkReader, Options, Sandbox, Stack, calls_of,
        flows_of, set_mocks,
    },
};
use iii_sdk::{
    CallRequest, IIIClient, InitOptions, RegisterFunction, WorkerIdentityMode, register_worker,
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
