//! `iii call sandbox::build` and `iii call sandbox::start` end to end: the `iii` binary, the
//! engine's sandbox router, and a fake adapter on the Rust SDK that serves the contract 1.4
//! `worker::*` calls (tech-specs/2026-11-19-iii-call-sandbox, section 4), or the 1.6 ones with
//! `mounts`.
//!
//! The request's `state_key` picks how the fake adapter behaves.

use std::{
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iii::EngineBuilder;
use iii_helpers::observability::OtelConfig;
use iii_sdk::runtime::{FunctionRef, WorkerMetadata};
use iii_sdk::{
    Error, IIIClient, InitOptions, OutputStream, RegisterFunction, WorkerIdentityMode,
    register_worker,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const WAIT: Duration = Duration::from_secs(15);
const ADAPTER: &str = "fake-adapter";

/// What the fake adapter saw.
#[derive(Default)]
struct Seen {
    started: Mutex<Option<Value>>,
    /// The last `worker::build` request.
    built: Mutex<Option<Value>>,
    /// The instance of `vm-1` that runs: the one `worker::start` named last.
    instance: AtomicU64,
    /// `worker::start` calls.
    starts: AtomicUsize,
    /// `worker::stop` calls, counted before they are checked.
    stop_requests: AtomicUsize,
    stopped: AtomicBool,
    build_aborted: AtomicBool,
    /// The VM exited ("exit-*" modes) or was stopped: `worker::status` says so.
    ended: Mutex<Option<(String, i32)>>,
}

struct TestEngine {
    _builder: EngineBuilder,
    _adapter: IIIClient,
    _dir: tempfile::TempDir,
    url: String,
    seen: Arc<Seen>,
}

async fn ready(function: &FunctionRef) {
    let deadline = Instant::now() + WAIT;
    while !function.local_dispatch_active() {
        assert!(Instant::now() < deadline, "the function never registered");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn record(stream: &str, line: &str, cursor: u64) -> String {
    json!({ "stream": stream, "line": line, "ts_ms": 1, "cursor": cursor }).to_string()
}

fn status(seen: &Seen) -> Value {
    let ended = seen.ended.lock().unwrap().clone();
    let instance = seen.instance.load(Ordering::SeqCst);
    match ended {
        None => json!({ "vm_id": "vm-1", "instance": instance, "state": "running",
                        "exit_code": null, "signal": null, "started_at_ms": 0,
                        "ended_at_ms": null }),
        Some((state, code)) => json!({ "vm_id": "vm-1", "instance": instance, "state": state,
                        "exit_code": code, "signal": null, "started_at_ms": 0, "ended_at_ms": 1 }),
    }
}

async fn start() -> TestEngine {
    start_with(false).await
}

/// An engine and a fake adapter; with `mounts`, a contract 1.6 adapter that announces
/// `worker.mounts`.
async fn start_with(mounts: bool) -> TestEngine {
    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let builder = EngineBuilder::new()
        .add_worker(
            "configuration",
            Some(json!({"adapter":{"name":"fs","config":{"directory":dir.path()}}})),
        )
        .add_worker(
            "iii-worker-manager",
            Some(json!({"host":"127.0.0.1","port":port})),
        )
        .build()
        .await
        .unwrap();
    for worker in builder.running() {
        worker
            .worker
            .start_background_tasks(worker.shutdown_tx.subscribe(), worker.shutdown_tx.clone())
            .await
            .unwrap();
    }
    let url = format!("ws://127.0.0.1:{port}");
    let adapter = register_worker(
        &url,
        InitOptions {
            metadata: Some(WorkerMetadata {
                name: ADAPTER.to_string(),
                ..WorkerMetadata::default()
            }),
            otel: Some(OtelConfig {
                enabled: Some(false),
                ..Default::default()
            }),
            identity: WorkerIdentityMode::Explicit,
            ..Default::default()
        },
    );
    adapter
        .wait_until_registered(WAIT)
        .await
        .expect("engine reachable");

    let seen = Arc::new(Seen::default());
    let id = |suffix: &str| format!("{ADAPTER}::{suffix}");
    let mut features = vec![
        "worker.scoped_auth",
        "worker.lease",
        "worker.logs_from_end",
        "worker.build",
        "worker.binary",
        "worker.prune",
    ];
    if mounts {
        features.push("worker.mounts");
    }
    let info = json!({
        "adapter": ADAPTER, "adapter_version": "0.5.0",
        "contract": { "major": 1, "minor": if mounts { 6 } else { 4 } },
        "features": features
    });
    let mut functions = vec![adapter.register_function(
        id("adapter::info"),
        RegisterFunction::new_async(move |_: Value| {
            let info = info.clone();
            async move { Ok::<_, Error>(info) }
        }),
    )];

    let build_seen = seen.clone();
    functions.push(adapter.register_function(
        id("worker::build"),
        RegisterFunction::new_async(move |req: Value| {
            let seen = build_seen.clone();
            async move {
                *seen.built.lock().unwrap() = Some(req.clone());
                let logs: OutputStream = serde_json::from_value(req["logs"].clone())?;
                logs.send_text(&record("stdout", "installing dependencies", 1))
                    .await?;
                logs.send_text(&record("stderr", "a warning", 2)).await?;
                if req["state_key"] == "build-hang" {
                    // A build that lasts as long as its output is read.
                    loop {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        if logs.write(&[0]).await.is_err() {
                            seen.build_aborted.store(true, Ordering::SeqCst);
                            return Err(Error::Runtime("the build was aborted".into()));
                        }
                    }
                }
                logs.close().await?;
                Ok::<_, Error>(json!({
                    "build_id": "sha256:abc",
                    "base_image": { "reference": "docker.io/iiidev/python", "digest": null },
                    "built_at_ms": 7
                }))
            }
        }),
    ));

    let start_seen = seen.clone();
    functions.push(adapter.register_function(
        id("worker::start"),
        RegisterFunction::new_async(move |req: Value| {
            let seen = start_seen.clone();
            async move {
                let mode = req["state_key"].as_str().unwrap_or_default().to_string();
                let first = seen.starts.fetch_add(1, Ordering::SeqCst) == 0;
                *seen.started.lock().unwrap() = Some(req);
                if mode.starts_with("slow-start") {
                    // A boot whose answer takes most of the stop's budget.
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                }
                // A boot of the same state is live: the adapter names it (S502). It is being
                // stopped by an earlier start, or it ends by itself.
                let live = match mode.as_str() {
                    "reattach-stopping" if first => Some(("stopped", 143)),
                    "reattach-exited" if first => Some(("exited", 3)),
                    _ => None,
                };
                if let Some((state, code)) = live {
                    seen.instance.store(1, Ordering::SeqCst);
                    *seen.ended.lock().unwrap() = Some((state.into(), code));
                    let fix = json!({ "vm_id": "vm-1", "instance": 1 });
                    let payload = iii_sandbox_contract::error_payload(
                        iii_sandbox_contract::SandboxErrorCode::S502,
                        "a boot of this state is live",
                        Some(fix),
                        None,
                    );
                    return Err(Error::Handler(payload.to_string()));
                }
                *seen.ended.lock().unwrap() = match mode.as_str() {
                    "exit-0" | "reattach-stopping" => Some(("exited".into(), 0)),
                    "exit-3" => Some(("exited".into(), 3)),
                    _ => None,
                };
                seen.instance.store(2, Ordering::SeqCst);
                Ok::<_, Error>(json!({ "vm_id": "vm-1", "instance": 2 }))
            }
        }),
    ));

    let logs_seen = seen.clone();
    functions.push(adapter.register_function(
        id("worker::logs"),
        RegisterFunction::new_async(move |req: Value| {
            let seen = logs_seen.clone();
            async move {
                let channel: OutputStream = serde_json::from_value(req["channel"].clone())?;
                channel.keep_open();
                let from_cursor = req["cursor"].as_u64().unwrap_or(0);
                tokio::spawn(async move {
                    if from_cursor < 1 {
                        let _ = channel
                            .send_text(&record("stdout", "hello from the guest", 1))
                            .await;
                        let _ = channel
                            .send_text(&record("stderr", "guest warning", 2))
                            .await;
                    }
                    // The stream stays open while the VM runs, and closes once it ended.
                    while seen.ended.lock().unwrap().is_none() {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        if channel.write(&[0]).await.is_err() {
                            return;
                        }
                    }
                    let _ = channel.close().await;
                });
                Ok::<_, Error>(json!({ "cursor": null }))
            }
        }),
    ));

    let status_seen = seen.clone();
    functions.push(adapter.register_function(
        id("worker::status"),
        RegisterFunction::new_async(move |_: Value| {
            let seen = status_seen.clone();
            async move { Ok::<_, Error>(status(&seen)) }
        }),
    ));

    let stop_seen = seen.clone();
    functions.push(adapter.register_function(
        id("worker::stop"),
        RegisterFunction::new_async(move |req: Value| {
            let seen = stop_seen.clone();
            async move {
                seen.stop_requests.fetch_add(1, Ordering::SeqCst);
                // Only the boot that runs is stopped: an older instance is no longer there.
                let live = seen.instance.load(Ordering::SeqCst);
                if req["vm_id"] != "vm-1" || req["instance"].as_u64() != Some(live) {
                    let payload = iii_sandbox_contract::error_payload(
                        iii_sandbox_contract::SandboxErrorCode::S503,
                        "no such boot of vm-1",
                        None,
                        None,
                    );
                    return Err(Error::Handler(payload.to_string()));
                }
                let started = seen.started.lock().unwrap().clone().unwrap_or_default();
                if started["state_key"]
                    .as_str()
                    .is_some_and(|mode| mode.ends_with("stop-hangs"))
                {
                    // An adapter that never confirms the stop.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                seen.stopped.store(true, Ordering::SeqCst);
                *seen.ended.lock().unwrap() = Some(("stopped".into(), 143));
                Ok::<_, Error>(status(&seen))
            }
        }),
    ));
    for function in &functions {
        ready(function).await;
    }
    TestEngine {
        _builder: builder,
        _adapter: adapter,
        _dir: dir,
        url,
        seen,
    }
}

/// The defaults Compose would hand a container's scripts, with `mode` as the state key.
fn defaults(mode: &str) -> String {
    let common = json!({
        "worker": "api", "adapter": ADAPTER, "namespace": "default",
        "auth": "scoped-token", "state_key": mode,
        "source": { "kind": "local", "host_path": "/srv/project/api" },
        "env": { "KEY": "secret" },
        "build_dir": "/srv/project/.iii/build/api"
    });
    let mut start = common.clone();
    start["build_id"] = json!("sha256:abc");
    start["engine_url"] = json!("ws://127.0.0.1:1");
    start["stop_grace_ms"] = json!(2000);
    let mut build = common;
    build["timeout_ms"] = json!(60_000);
    // Under the namespace the calls resolve in: they name none, so `default`.
    json!({ "default": { "sandbox::start": start, "sandbox::build": build } }).to_string()
}

fn iii_call(engine: &TestEngine, mode: &str, args: &[&str]) -> (Command, tempfile::TempDir) {
    let cwd = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_iii"));
    command
        .arg("call")
        .args(args)
        .args(["--engine", &engine.url])
        .current_dir(cwd.path())
        .env_remove("III_URL")
        .env("III_CALL_DEFAULTS", defaults(mode))
        .env("III_TELEMETRY_ENABLED", "false")
        .kill_on_drop(true);
    (command, cwd)
}

async fn output(mut command: Command) -> std::process::Output {
    tokio::time::timeout(WAIT, command.output())
        .await
        .expect("iii call ended")
        .expect("iii call ran")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_exits_with_0_prints_its_output_and_succeeds() {
    let engine = start().await;
    let (command, _cwd) = iii_call(
        &engine,
        "exit-0",
        &["sandbox::start", "worker=api", "command=python main.py"],
    );
    let out = output(command).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "hello from the guest\n");
    assert_eq!(text(&out.stderr), "guest warning\n");

    let started = engine.seen.started.lock().unwrap().clone().unwrap();
    assert_eq!(started["worker_name"], "api");
    assert_eq!(started["auth"], "scoped-token");
    assert_eq!(started["env"]["KEY"], "secret");
    assert_eq!(started["source"]["run_override"], "python main.py");
    assert_eq!(started["build"]["build_id"], "sha256:abc");
    assert_eq!(started["build"]["build_dir"], "/srv/project/.iii/build/api");
}

/// A boot it reattached to that turns out to be stopped by an earlier start (whose caller died)
/// is not this call's end: the call boots once more and follows the new boot.
#[tokio::test(flavor = "multi_thread")]
async fn a_reattached_vm_that_was_being_stopped_is_booted_again() {
    let engine = start().await;
    let (command, _cwd) = iii_call(
        &engine,
        "reattach-stopping",
        &["sandbox::start", "worker=api"],
    );
    let out = output(command).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("reattached to VM vm-1 instance 1"),
        "{stderr}"
    );
    assert!(
        stderr.contains("was stopped by an earlier start; booting it again"),
        "{stderr}"
    );
    assert_eq!(engine.seen.starts.load(Ordering::SeqCst), 2);
}

/// A reattached VM that ends by itself is the call's end: no second boot.
#[tokio::test(flavor = "multi_thread")]
async fn a_reattached_vm_that_exits_by_itself_ends_the_call() {
    let engine = start().await;
    let (command, _cwd) = iii_call(
        &engine,
        "reattach-exited",
        &["sandbox::start", "worker=api"],
    );
    let out = output(command).await;
    assert_eq!(out.status.code(), Some(3));
    assert!(
        text(&out.stderr).contains("WORKER_EXITED"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(engine.seen.starts.load(Ordering::SeqCst), 1);
}

/// The VM's own code is the command's: Compose reads it from the exit status of `scripts.run`.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_fails_makes_the_call_exit_with_its_code() {
    let engine = start().await;
    let (command, _cwd) = iii_call(&engine, "exit-3", &["sandbox::start", "worker=api"]);
    let out = output(command).await;
    assert_eq!(out.status.code(), Some(3));
    let stderr = text(&out.stderr);
    assert!(stderr.contains("WORKER_EXITED"), "{stderr}");
    assert!(stderr.contains("exited with code 3"), "{stderr}");
    assert!(stderr.contains(r#""details":{"exit_code":3}"#), "{stderr}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_stops_the_vm_and_the_call_exits_with_the_stop() {
    let engine = start().await;
    let (mut command, _cwd) = iii_call(
        &engine,
        "run",
        &["sandbox::start", "worker=api", "--print-result"],
    );
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = tokio::time::timeout(WAIT, lines.next_line())
        .await
        .expect("the guest wrote")
        .unwrap();
    assert_eq!(first.as_deref(), Some("hello from the guest"));

    let pid = child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let mut rest = Vec::new();
    while let Ok(Some(line)) = tokio::time::timeout(WAIT, lines.next_line())
        .await
        .expect("iii call ended its output")
    {
        rest.push(line);
    }
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("iii call exited")
        .unwrap();
    assert!(status.success(), "exited with {status}");
    assert!(
        engine.seen.stopped.load(Ordering::SeqCst),
        "worker::stop was not called"
    );
    let rest = rest.join("\n");
    assert!(rest.contains("\"stopped\": true"), "{rest}");
    // The boot `worker::start` named is the one stopped and answered for.
    assert!(rest.contains("\"instance\": 2"), "{rest}");
    assert!(rest.contains("\"exit_code\": 143"), "{rest}");
}

/// A stop the adapter does not confirm within `stop_grace_ms`, or one never asked with 0, is not
/// answered as a stop: the call fails `TIMED_OUT`, the VM left to the adapter's lease.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_unconfirmed_stop_fails_the_call_with_timed_out() {
    for (mode, grace) in [("stop-hangs", 300), ("run", 0)] {
        let engine = start().await;
        let mut defaults: Value = serde_json::from_str(&defaults(mode)).unwrap();
        defaults["default"]["sandbox::start"]["stop_grace_ms"] = json!(grace);
        let (mut command, _cwd) = iii_call(&engine, mode, &["sandbox::start", "worker=api"]);
        command.env("III_CALL_DEFAULTS", defaults.to_string());
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let first = tokio::time::timeout(WAIT, lines.next_line())
            .await
            .expect("the guest wrote")
            .unwrap();
        assert_eq!(first.as_deref(), Some("hello from the guest"), "{mode}");

        let pid = child.id().unwrap().to_string();
        assert!(
            std::process::Command::new("kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        let out = tokio::time::timeout(WAIT, child.wait_with_output())
            .await
            .expect("iii call exited")
            .unwrap();
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{mode}: {stderr}");
        assert!(stderr.contains("TIMED_OUT"), "{mode}: {stderr}");
        assert!(
            stderr.contains("did not confirm the stop of VM vm-1 instance 2"),
            "{mode}: {stderr}"
        );
        if grace == 0 {
            assert_eq!(
                engine.seen.stop_requests.load(Ordering::SeqCst),
                0,
                "no budget, no worker::stop"
            );
        }
    }
}

/// A caller that leaves during the boot gives the boot's answer and the stop one budget
/// together: the stop gets only what the answer left of `stop_grace_ms`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_that_leaves_during_the_boot_gives_the_stop_what_is_left() {
    let engine = start().await;
    let mode = "slow-start-stop-hangs";
    let (mut command, _cwd) = iii_call(&engine, mode, &["sandbox::start", "worker=api"]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = command.spawn().unwrap();
    let deadline = Instant::now() + WAIT;
    while engine.seen.starts.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "worker::start was never asked");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let pid = child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let out = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .expect("iii call exited")
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let budget: u64 = stderr
        .split("did not confirm the stop of VM vm-1 instance 2 within ")
        .nth(1)
        .and_then(|rest| rest.split("ms").next())
        .and_then(|ms| ms.parse().ok())
        .unwrap_or_else(|| panic!("no stop budget in: {stderr}"));
    // `stop_grace_ms` is 2000 and the answer took about 1500 of it.
    assert!(budget < 1000, "the stop got {budget}ms: {stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_prints_its_output_and_answers_with_the_image() {
    let engine = start().await;
    let (command, _cwd) = iii_call(
        &engine,
        "build-ok",
        &["sandbox::build", "worker=api", "--print-result"],
    );
    let out = output(command).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.starts_with("installing dependencies\n"), "{stdout}");
    assert!(stdout.contains("\"build_id\": \"sha256:abc\""), "{stdout}");
    assert!(
        stdout.contains("\"adapter_version\": \"0.5.0\""),
        "{stdout}"
    );
    assert_eq!(text(&out.stderr), "a warning\n");
}

/// A binary's executable is found, not declared: the build names the one the guest runs before
/// the adapter's own output.
#[tokio::test(flavor = "multi_thread")]
async fn a_binary_build_says_which_executable_the_guest_runs() {
    let engine = start().await;
    let mut defaults: Value = serde_json::from_str(&defaults("build-ok")).unwrap();
    defaults["default"]["sandbox::build"]["source"] = json!({
        "kind": "binary", "package": "indexer",
        "host_path": "/srv/project/.iii/workers/api", "executable": "bin/indexer"
    });
    // A binary has no image of its own: the adapter contract requires the base image.
    defaults["default"]["sandbox::build"]["base_image"] = json!("docker.io/library/alpine:3.20");
    let (mut command, _cwd) = iii_call(&engine, "build-ok", &["sandbox::build", "worker=api"]);
    command.env("III_CALL_DEFAULTS", defaults.to_string());
    let out = output(command).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "indexer: the guest runs bin/indexer from /srv/project/.iii/workers/api\n\
         installing dependencies\n"
    );
    let built = engine.seen.built.lock().unwrap().clone().unwrap();
    assert_eq!(built["base_image"], "docker.io/library/alpine:3.20");
    assert_eq!(built["source"]["kind"], "binary");
    assert_eq!(built["source"]["executable"], "bin/indexer");
    // No mounts: no field, so an adapter older than 1.6 reads the request as before.
    assert!(built.get("mounts").is_none(), "{built}");
}

/// The defaults of `mode` with `mounts` in both requests, as Compose sends them for a project
/// with `worker-clients/`.
fn defaults_with_mounts(mode: &str, mounts: &Value) -> String {
    let mut defaults: Value = serde_json::from_str(&defaults(mode)).unwrap();
    for function in ["sandbox::build", "sandbox::start"] {
        defaults["default"][function]["mounts"] = mounts.clone();
    }
    defaults.to_string()
}

fn clients_mount() -> Value {
    json!([{ "host_path": "/srv/project/worker-clients", "guest_path": "/worker-clients",
             "read_only": true }])
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mounts_reach_worker_build_and_worker_start() {
    let engine = start_with(true).await;
    let (mut command, _cwd) = iii_call(&engine, "build-ok", &["sandbox::build", "worker=api"]);
    command.env(
        "III_CALL_DEFAULTS",
        defaults_with_mounts("build-ok", &clients_mount()),
    );
    let out = output(command).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    let built = engine.seen.built.lock().unwrap().clone().unwrap();
    assert_eq!(built["mounts"], clients_mount());

    let (mut command, _cwd) = iii_call(&engine, "exit-0", &["sandbox::start", "worker=api"]);
    command.env(
        "III_CALL_DEFAULTS",
        defaults_with_mounts("exit-0", &clients_mount()),
    );
    let out = output(command).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    let started = engine.seen.started.lock().unwrap().clone().unwrap();
    assert_eq!(started["mounts"], clients_mount());
}

/// An adapter older than 1.6 would boot without the folder: the router refuses before any
/// `worker::*` call, and names the feature and the folder.
#[tokio::test(flavor = "multi_thread")]
async fn mounts_need_an_adapter_with_worker_mounts() {
    let engine = start().await;
    for (function, mode) in [("sandbox::build", "build-ok"), ("sandbox::start", "exit-0")] {
        let (mut command, _cwd) = iii_call(&engine, mode, &[function, "worker=api"]);
        command.env(
            "III_CALL_DEFAULTS",
            defaults_with_mounts(mode, &clients_mount()),
        );
        let out = output(command).await;
        assert_eq!(out.status.code(), Some(1), "{function}");
        let stderr = text(&out.stderr);
        assert!(stderr.contains("SANDBOX_MOUNTS_UNSUPPORTED"), "{stderr}");
        assert!(
            stderr.contains(
                "fake-adapter 0.5.0 does not support worker.mounts, which the VM needs from \
                 sandbox contract 1.6 to mount /srv/project/worker-clients at /worker-clients"
            ),
            "{stderr}"
        );
    }
    assert!(engine.seen.built.lock().unwrap().is_none());
    assert!(engine.seen.started.lock().unwrap().is_none());
}

/// The contract's rules hold before the adapter is asked: no mount over `/workspace`.
#[tokio::test(flavor = "multi_thread")]
async fn a_mount_that_breaks_the_rules_is_refused() {
    let engine = start_with(true).await;
    let over_workspace =
        json!([{ "host_path": "/srv/project/x", "guest_path": "/workspace/x", "read_only": true }]);
    for (function, mode) in [("sandbox::build", "build-ok"), ("sandbox::start", "exit-0")] {
        let (mut command, _cwd) = iii_call(&engine, mode, &[function, "worker=api"]);
        command.env(
            "III_CALL_DEFAULTS",
            defaults_with_mounts(mode, &over_workspace),
        );
        let out = output(command).await;
        assert_eq!(out.status.code(), Some(1), "{function}");
        let stderr = text(&out.stderr);
        assert!(stderr.contains("SANDBOX_INVALID_REQUEST"), "{stderr}");
        assert!(stderr.contains("which a mount may not hide"), "{stderr}");
    }
    assert!(engine.seen.built.lock().unwrap().is_none());
    assert!(engine.seen.started.lock().unwrap().is_none());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_cancels_a_build_and_the_adapter_aborts_it() {
    let engine = start().await;
    let (mut command, _cwd) = iii_call(&engine, "build-hang", &["sandbox::build", "worker=api"]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = tokio::time::timeout(WAIT, lines.next_line())
        .await
        .expect("the build wrote")
        .unwrap();
    assert_eq!(first.as_deref(), Some("installing dependencies"));

    let pid = child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let out = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .expect("iii call exited")
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.contains("OPERATION_CANCELLED"), "{stderr}");
    let deadline = Instant::now() + WAIT;
    while !engine.seen.build_aborted.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "the adapter never saw the build's output close"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_on_a_package_is_refused() {
    let engine = start().await;
    let mut defaults: Value = serde_json::from_str(&defaults("exit-0")).unwrap();
    defaults["default"]["sandbox::start"]["source"] =
        json!({ "kind": "bundle", "package": "api", "host_path": "/srv/project/.iii/workers/api" });
    let (mut command, _cwd) = iii_call(
        &engine,
        "exit-0",
        &["sandbox::start", "worker=api", "command=sh"],
    );
    command.env("III_CALL_DEFAULTS", defaults.to_string());
    let out = output(command).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("SANDBOX_INVALID_REQUEST"));
    assert!(engine.seen.started.lock().unwrap().is_none());
}
