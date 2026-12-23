//! `iii call` against a real engine: the streams a call carries, the first signal as a stop, and
//! `III_CALL_DEFAULTS` (tech-specs/2026-11-19-iii-call-sandbox, section 3).

use std::{
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use iii::EngineBuilder;
use iii_helpers::observability::OtelConfig;
use iii_sdk::protocol::CallRequest;
use iii_sdk::runtime::{FunctionRef, WorkerMetadata};
use iii_sdk::{
    Error, IIIClient, InitOptions, InputStream, OutputStream, RegisterFunction, WorkerIdentityMode,
    register_worker,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

const WAIT: Duration = Duration::from_secs(10);

struct TestEngine {
    _builder: EngineBuilder,
    _sdk: IIIClient,
    /// A worker in the `orders` namespace, with a function id `default` has too.
    _orders: IIIClient,
    _dir: tempfile::TempDir,
    url: String,
    /// Set by `cli-streams::ticks` once a write failed: its caller left.
    stopped: Arc<AtomicBool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Lines {
    count: u32,
    stdout: OutputStream,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Both {
    stdout: OutputStream,
    stderr: OutputStream,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Ticks {
    stdout: OutputStream,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Echo {
    stdin: InputStream,
    stdout: OutputStream,
}

/// Binds stdin and never reads it.
#[derive(Deserialize, schemars::JsonSchema)]
struct Ignore {
    #[serde(rename = "stdin")]
    _stdin: InputStream,
    stdout: OutputStream,
}

/// What `cli-streams::endless` answers once it was stopped: a stream that never ends.
#[derive(Serialize, schemars::JsonSchema)]
struct Endless {
    stopped: bool,
    stdout: InputStream,
}

#[derive(Serialize, schemars::JsonSchema)]
struct Exported {
    rows: u32,
    stdout: InputStream,
}

async fn ready(function: &FunctionRef) {
    let deadline = Instant::now() + WAIT;
    while !function.local_dispatch_active() {
        assert!(Instant::now() < deadline, "the function never registered");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Builds the engine and starts its workers, the worker manager on `port`. On a failure, the
/// workers already started are shut down.
async fn listen(dir: &std::path::Path, port: u16) -> anyhow::Result<EngineBuilder> {
    let builder = EngineBuilder::new()
        .add_worker(
            "configuration",
            Some(json!({"adapter":{"name":"fs","config":{"directory":dir}}})),
        )
        .add_worker(
            "iii-worker-manager",
            Some(json!({"host":"127.0.0.1","port":port})),
        )
        .build()
        .await?;
    for worker in builder.running() {
        if let Err(error) = worker
            .worker
            .start_background_tasks(worker.shutdown_tx.subscribe(), worker.shutdown_tx.clone())
            .await
        {
            for worker in builder.running() {
                let _ = worker.shutdown_tx.send(true);
            }
            return Err(error);
        }
    }
    Ok(builder)
}

async fn start() -> TestEngine {
    // The port is free when it is picked, not reserved: another test, or another process, can
    // bind it before the engine does. Losing that race costs a retry on another port, a bounded
    // number of times, never the test.
    let mut attempt = 1;
    let (builder, dir, port) = loop {
        let dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        match listen(dir.path(), port).await {
            Ok(builder) => break (builder, dir, port),
            Err(error) if attempt < 5 => {
                eprintln!("the engine did not start on port {port}, retrying: {error:#}");
                attempt += 1;
            }
            Err(error) => panic!("the engine did not start: {error:#}"),
        }
    };
    let url = format!("ws://127.0.0.1:{port}");
    let sdk = register_worker(
        &url,
        InitOptions {
            metadata: Some(WorkerMetadata {
                name: "cli-streams".to_string(),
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
    sdk.wait_until_registered(WAIT)
        .await
        .expect("engine reachable");

    let stopped = Arc::new(AtomicBool::new(false));
    let mut functions = vec![
        sdk.register_function(
            "cli-streams::lines",
            RegisterFunction::new_async(|req: Lines| async move {
                for n in 1..=req.count {
                    req.stdout.write(format!("line {n}\n").as_bytes()).await?;
                }
                Ok::<_, Error>(json!({ "written": req.count }))
            }),
        ),
        sdk.register_function(
            "cli-streams::both",
            RegisterFunction::new_async(|req: Both| async move {
                req.stdout.write(b"to stdout\n").await?;
                req.stderr.write(b"to stderr\n").await?;
                Ok::<_, Error>(json!({}))
            }),
        ),
        sdk.register_function(
            "cli-streams::echo",
            RegisterFunction::new_async(|req: Echo| async move {
                let text = req.stdin.text().await?;
                req.stdout.write(text.to_uppercase().as_bytes()).await?;
                Ok::<_, Error>(json!({}))
            }),
        ),
        // Reads its stdin and answers success even when the stream was aborted.
        sdk.register_function(
            "cli-streams::tolerant",
            RegisterFunction::new_async(|req: Echo| async move {
                let text = req.stdin.text().await.unwrap_or_default();
                req.stdout.write(text.as_bytes()).await?;
                Ok::<_, Error>(json!({}))
            }),
        ),
        sdk.register_function(
            "cli-streams::ignore",
            RegisterFunction::new_async(|req: Ignore| async move {
                req.stdout.write(b"done\n").await?;
                Ok::<_, Error>(json!({}))
            }),
        ),
        sdk.register_function(
            "cli-streams::export",
            RegisterFunction::new_async(|_: Value| async move {
                Ok::<_, Error>(Exported {
                    rows: 2,
                    stdout: InputStream::from_bytes("a,1\nb,2\n"),
                })
            }),
        ),
        // Answers with the payload it got and the namespace it runs in.
        sdk.register_function(
            "cli-streams::payload",
            RegisterFunction::new_async(|req: Value| async move {
                Ok::<_, Error>(json!({ "namespace": "default", "payload": req }))
            }),
        ),
        // Answers with a result stream far bigger than a pipe holds.
        sdk.register_function(
            "cli-streams::flood",
            RegisterFunction::new_async(|_: Value| async move {
                Ok::<_, Error>(Exported {
                    rows: 0,
                    stdout: InputStream::from_bytes(vec![b'x'; 8 << 20]),
                })
            }),
        ),
        sdk.register_function(
            "cli-streams::fail",
            RegisterFunction::new_async(|_: Value| async move {
                Err::<Value, _>(Error::Runtime("it failed".into()))
            }),
        ),
        sdk.register_function(
            "cli-streams::slow",
            RegisterFunction::new_async(|_: Value| async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok::<_, Error>(json!({}))
            }),
        ),
    ];
    let seen = stopped.clone();
    functions.push(sdk.register_function(
        "cli-streams::ticks",
        RegisterFunction::new_async(move |req: Ticks| {
            let seen = seen.clone();
            async move {
                req.stdout.write(b"ready\n").await?;
                loop {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    if req.stdout.write(b"tick\n").await.is_err() {
                        seen.store(true, Ordering::SeqCst);
                        return Ok::<_, Error>(json!({ "stopped": true }));
                    }
                }
            }
        }),
    ));
    // Like `ticks`, but once stopped it answers with a result stream it keeps open for good.
    let client = sdk.clone();
    let held = Arc::new(std::sync::Mutex::new(Vec::new()));
    functions.push(sdk.register_function(
        "cli-streams::endless",
        RegisterFunction::new_async(move |req: Ticks| {
            let client = client.clone();
            let held = held.clone();
            async move {
                req.stdout.write(b"ready\n").await?;
                while req.stdout.write(b"tick\n").await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let pipe = client.pipe().await?;
                held.lock().unwrap().push(pipe.output);
                Ok::<_, Error>(Endless {
                    stopped: true,
                    stdout: pipe.input,
                })
            }
        }),
    ));
    let orders = register_worker(
        &url,
        InitOptions {
            metadata: Some(WorkerMetadata {
                name: "cli-streams-orders".to_string(),
                ..WorkerMetadata::default()
            }),
            otel: Some(OtelConfig {
                enabled: Some(false),
                ..Default::default()
            }),
            namespace: Some("orders".to_string()),
            identity: WorkerIdentityMode::Explicit,
            ..Default::default()
        },
    );
    orders
        .wait_until_registered(WAIT)
        .await
        .expect("engine reachable");
    functions.push(orders.register_function(
        "cli-streams::payload",
        RegisterFunction::new_async(|req: Value| async move {
            Ok::<_, Error>(json!({ "namespace": "orders", "payload": req }))
        }),
    ));
    for function in &functions {
        ready(function).await;
    }
    TestEngine {
        _builder: builder,
        _sdk: sdk,
        _orders: orders,
        _dir: dir,
        url,
        stopped,
    }
}

/// `iii call` with `args`, against `url`, from an empty directory and without `III_URL`.
fn iii_call(url: &str, cwd: &std::path::Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_iii"));
    command
        .arg("call")
        .args(args)
        .args(["--engine", url])
        .current_dir(cwd)
        .env_remove("III_URL")
        .env_remove("III_CALL_DEFAULTS")
        .env_remove("III_NAMESPACE")
        .env("III_TELEMETRY_ENABLED", "false")
        .kill_on_drop(true);
    command
}

async fn output(mut command: Command) -> std::process::Output {
    tokio::time::timeout(WAIT, command.output())
        .await
        .expect("the command ended")
        .expect("the command ran")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn bound_streams_carry_the_output_and_the_input() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();

    // The schema binds `stdout`; the result is not printed beside the streamed output.
    let out = output(iii_call(
        &engine.url,
        cwd.path(),
        &["cli-streams::lines", "count=3"],
    ))
    .await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "line 1\nline 2\nline 3\n");

    // `--print-result` prints it after the streams ended.
    let out = output(iii_call(
        &engine.url,
        cwd.path(),
        &["cli-streams::lines", "count=1", "--print-result"],
    ))
    .await;
    let stdout = text(&out.stdout);
    assert!(stdout.starts_with("line 1\n"), "{stdout}");
    assert!(stdout.contains("\"written\": 1"), "{stdout}");

    // stdout and stderr go each to their own descriptor.
    let out = output(iii_call(&engine.url, cwd.path(), &["cli-streams::both"])).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "to stdout\n");
    assert_eq!(text(&out.stderr), "to stderr\n");

    // stdin is bound too.
    let mut echo = iii_call(&engine.url, cwd.path(), &["cli-streams::echo"]);
    echo.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = echo.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut stdin, b"hello")
        .await
        .unwrap();
    drop(stdin);
    let out = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "HELLO");

    // `--no-follow` sends no stream, and the function, which needs one, refuses the payload.
    let out = output(iii_call(
        &engine.url,
        cwd.path(),
        &["cli-streams::lines", "count=1", "--no-follow"],
    ))
    .await;
    assert_eq!(out.status.code(), Some(1));
}

/// A function that answers without reading its stdin ends the call, though the parent keeps the
/// stdin pipe open: no read of it holds up the exit.
#[tokio::test(flavor = "multi_thread")]
async fn an_unread_stdin_does_not_hold_up_the_exit() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let mut command = iii_call(&engine.url, cwd.path(), &["cli-streams::ignore"]);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let _open = child.stdin.take().unwrap();
    let out = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .expect("iii call exited while its stdin stayed open")
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "done\n");
}

/// Input this process could not read is lost: the call fails, though the function took the
/// aborted stream and answered success.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_stdin_fails_the_call() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let mut command = iii_call(&engine.url, cwd.path(), &["cli-streams::tolerant"]);
    // Reading a directory fails (EISDIR).
    command.stdin(std::fs::File::open(cwd.path()).unwrap());
    let out = output(command).await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("the stdin stream failed"), "{stderr}");
}

/// A script Compose starts carries its container's `III_WORKER_NAME` and `III_NAMESPACE`. The
/// call must not take that name: here a live worker holds it, and the call still runs.
#[tokio::test(flavor = "multi_thread")]
async fn the_call_does_not_take_the_worker_name_of_its_process() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();

    // The name and namespace the fixture worker holds.
    let mut command = iii_call(&engine.url, cwd.path(), &["cli-streams::lines", "count=1"]);
    command
        .env("III_WORKER_NAME", "cli-streams")
        .env("III_NAMESPACE", "default");
    let out = output(command).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "line 1\n");

    // `--help` reads the schema through its own connection, which takes no name either.
    let mut command = iii_call(&engine.url, cwd.path(), &["cli-streams::lines", "--help"]);
    command
        .env("III_WORKER_NAME", "cli-streams")
        .env("III_NAMESPACE", "default");
    let out = output(command).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("count"), "{}", text(&out.stdout));
}

/// Without `-n` a call resolves in `default`, as `--help` says, also from a process whose
/// `III_NAMESPACE` names another namespace, as every script Compose starts does.
#[tokio::test(flavor = "multi_thread")]
async fn iii_namespace_does_not_route_a_call_without_n() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();

    let mut command = iii_call(&engine.url, cwd.path(), &["cli-streams::lines", "count=2"]);
    command.env("III_NAMESPACE", "elsewhere");
    let out = output(command).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "line 1\nline 2\n");

    // `-n` still routes where it says.
    let out = output(iii_call(
        &engine.url,
        cwd.path(),
        &["cli-streams::lines", "count=2", "-n", "elsewhere"],
    ))
    .await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("elsewhere"),
        "{}",
        text(&out.stderr)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn result_streams_are_followed_unless_asked_not_to() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();

    let out = output(iii_call(&engine.url, cwd.path(), &["cli-streams::export"])).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "a,1\nb,2\n");

    let out = output(iii_call(
        &engine.url,
        cwd.path(),
        &["cli-streams::export", "--no-follow"],
    ))
    .await;
    let result: Value = serde_json::from_slice(&out.stdout).expect("the result as JSON");
    assert_eq!(result["rows"], 2);
    assert_eq!(result["stdout"]["direction"], "read");
}

#[tokio::test(flavor = "multi_thread")]
async fn defaults_come_from_the_environment_for_their_function_only() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let defaults =
        r#"{"default": {"cli-streams::lines": {"count": 2}, "other::fn": {"count": 9}}}"#;

    let mut command = iii_call(&engine.url, cwd.path(), &["cli-streams::lines"]);
    command.env("III_CALL_DEFAULTS", defaults);
    let out = output(command).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "line 1\nline 2\n");

    // A key=value pair overrides the default.
    let mut command = iii_call(&engine.url, cwd.path(), &["cli-streams::lines", "count=1"]);
    command.env("III_CALL_DEFAULTS", defaults);
    let out = output(command).await;
    assert_eq!(text(&out.stdout), "line 1\n");

    // A value that is not a JSON object is a usage error, which quotes nothing of it.
    let mut command = iii_call(&engine.url, cwd.path(), &["cli-streams::lines"]);
    command.env("III_CALL_DEFAULTS", "secret-token");
    let out = output(command).await;
    assert_eq!(out.status.code(), Some(2));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("III_CALL_DEFAULTS is not valid JSON"),
        "{stderr}"
    );
    assert!(!stderr.contains("secret-token"), "{stderr}");
}

/// An entry of `III_CALL_DEFAULTS` is for its function id in the namespace it is written under:
/// the same function id in another namespace, another handler, receives nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn defaults_reach_only_the_namespace_they_are_written_under() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let defaults = r#"{"orders": {"cli-streams::payload": {"token": "orders-token"}}}"#;
    let call = |args: &[&str]| {
        let mut command = iii_call(&engine.url, cwd.path(), args);
        command.env("III_CALL_DEFAULTS", defaults);
        command
    };

    // Without `-n` the call resolves in `default`: the token written for `orders` stays out.
    let out = output(call(&["cli-streams::payload"])).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["namespace"], "default", "{result}");
    assert!(result["payload"].get("token").is_none(), "{result}");

    // In `orders` it is the entry's own.
    let out = output(call(&["cli-streams::payload", "-n", "orders"])).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["namespace"], "orders", "{result}");
    assert_eq!(result["payload"]["token"], "orders-token", "{result}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_call_prints_its_error_on_one_line() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let out = output(iii_call(&engine.url, cwd.path(), &["cli-streams::fail"])).await;
    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    let line = stderr
        .lines()
        .find(|line| line.starts_with("Error: "))
        .unwrap_or_else(|| panic!("no error line: {stderr}"));
    let error: Value = serde_json::from_str(&line["Error: ".len()..]).expect("one JSON line");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("it failed")),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_function_times_out_without_blaming_the_engine() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let out = output(iii_call(
        &engine.url,
        cwd.path(),
        &["cli-streams::slow", "--timeout-ms", "300"],
    ))
    .await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Timed out: cli-streams::slow did not answer within 300 ms")
            && stderr.contains("The engine is connected"),
        "{stderr}"
    );
    assert!(!stderr.contains("Is the engine running"), "{stderr}");
}

/// Arguments that cannot make a call exit with 2 before anything is sent: no engine listens at
/// `NOWHERE`, so a case that got past its check would fail to connect instead.
#[tokio::test(flavor = "multi_thread")]
async fn usage_errors_exit_with_2_before_any_call() {
    const NOWHERE: &str = "ws://127.0.0.1:9";
    let cwd = tempfile::tempdir().unwrap();
    let cases: &[(&str, &[&str], &str)] = &[(
        "http://localhost",
        &["cli-streams::lines"],
        "must start with ws://",
    )];
    for (engine, args, expected) in cases {
        let out = output(iii_call(engine, cwd.path(), args)).await;
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }

    // Defaults that are not UTF-8 are refused, not read as unset.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut command = iii_call(NOWHERE, cwd.path(), &["cli-streams::lines"]);
        command.env(
            "III_CALL_DEFAULTS",
            std::ffi::OsStr::from_bytes(b"{\"cli-streams::lines\": {\"count\": 2}}\xff"),
        );
        let out = output(command).await;
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("III_CALL_DEFAULTS is not valid UTF-8"),
            "{stderr}"
        );
    }
}

/// `iii observe` with `args`, against `url`, from an empty directory and without `III_URL`, its
/// stdout and stderr piped.
fn iii_observe(url: &str, cwd: &std::path::Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_iii"));
    command
        .arg("observe")
        .args(args)
        .args(["--engine", url])
        .current_dir(cwd)
        .env_remove("III_URL")
        .env_remove("III_NAMESPACE")
        .env("III_TELEMETRY_ENABLED", "false")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// The stderr of `iii observe`, line by line.
type Stderr = tokio::io::Lines<BufReader<tokio::process::ChildStderr>>;

/// Waits for the line `iii observe` writes to stderr once its observer is active, and hands the
/// reader back: dropped, it would close the pipe the command still writes its errors into.
async fn observing(child: &mut tokio::process::Child) -> Stderr {
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let line = tokio::time::timeout(WAIT, stderr.next_line())
        .await
        .expect("the observer became active")
        .unwrap()
        .unwrap_or_default();
    assert!(line.starts_with("Observing cli-streams::payload"), "{line}");
    stderr
}

/// What `iii observe` wrote to stderr after the line [`observing`] read, once it exited.
async fn rest(mut stderr: Stderr) -> String {
    let mut rest = String::new();
    while let Some(line) = tokio::time::timeout(WAIT, stderr.next_line())
        .await
        .expect("stderr ended")
        .unwrap()
    {
        rest.push_str(&line);
        rest.push('\n');
    }
    rest
}

/// How many observers `cli-streams::payload` has.
async fn observers(engine: &TestEngine) -> usize {
    engine
        ._sdk
        .call(CallRequest::new(
            "engine::observers::list",
            json!({ "function_id": "cli-streams::payload" }),
        ))
        .await
        .unwrap()["observers"]
        .as_array()
        .unwrap()
        .len()
}

/// `iii observe --once` prints the call it observed as one JSON line, exits 0 and leaves no
/// observer behind; a reader that stops reading ends a plain `iii observe` with 0 as well.
#[tokio::test(flavor = "multi_thread")]
async fn observe_prints_one_json_line_per_call_and_removes_its_observer() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let call = || {
        engine
            ._sdk
            .call(CallRequest::new("cli-streams::payload", json!({ "n": 1 })))
    };

    let mut child = iii_observe(
        &engine.url,
        cwd.path(),
        &["cli-streams::payload", "--once", "--timeout-ms", "10000"],
    )
    .spawn()
    .unwrap();
    let stderr = observing(&mut child).await;
    assert_eq!(observers(&engine).await, 1);
    call().await.unwrap();
    let out = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .expect("iii observe --once exited")
        .unwrap();
    let stderr = rest(stderr).await;
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let stdout = text(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "{stdout}");
    let observed: Value = serde_json::from_str(lines[0]).expect("one JSON line");
    assert_eq!(
        observed["function_id"], "cli-streams::payload",
        "{observed}"
    );
    assert_eq!(observed["input"], json!({ "n": 1 }), "{observed}");
    assert_eq!(
        observed["output"]["payload"],
        json!({ "n": 1 }),
        "{observed}"
    );
    assert_eq!(
        observers(&engine).await,
        0,
        "the observer outlived the command"
    );

    // `iii observe ... | head -1`: the reader is gone, and the next observation ends the command.
    let mut child = iii_observe(&engine.url, cwd.path(), &["cli-streams::payload"])
        .spawn()
        .unwrap();
    let stderr = observing(&mut child).await;
    drop(child.stdout.take());
    call().await.unwrap();
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("iii observe exited once its reader left")
        .unwrap();
    let stderr = rest(stderr).await;
    assert_eq!(status.code(), Some(0), "exited with {status}: {stderr}");
    assert_eq!(
        observers(&engine).await,
        0,
        "the observer outlived the command"
    );
}

/// The ways `iii observe` ends without printing: `--once` that saw nothing by `--timeout-ms`
/// exits 124, an observer the engine refuses exits 1 with the engine's code, and so does an engine
/// nobody listens on.
#[tokio::test(flavor = "multi_thread")]
async fn observe_that_prints_nothing_exits_non_zero() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();

    let out = output(iii_observe(
        &engine.url,
        cwd.path(),
        &["cli-streams::payload", "--once", "--timeout-ms", "2000"],
    ))
    .await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(124), "{stderr}");
    assert_eq!(text(&out.stdout), "");
    assert!(
        stderr.contains("no call of cli-streams::payload was observed within 2000 ms"),
        "{stderr}"
    );

    let out = output(iii_observe(
        &engine.url,
        cwd.path(),
        &[
            "cli-streams::payload",
            "--filter",
            r#"{"input.n":{"$unknown":1}}"#,
        ],
    ))
    .await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Error: INVALID_FILTER"), "{stderr}");

    // Free when it was picked, and nobody listens on it.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let out = output(iii_observe(
        &format!("ws://127.0.0.1:{port}"),
        cwd.path(),
        &["cli-streams::payload", "--timeout-ms", "500"],
    ))
    .await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("could not reach the engine"), "{stderr}");
}

/// SIGTERM ends `iii observe` with 143, and the observer goes with it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_ends_observe_with_143_and_removes_its_observer() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let mut child = iii_observe(&engine.url, cwd.path(), &["cli-streams::payload"])
        .spawn()
        .unwrap();
    let stderr = observing(&mut child).await;
    assert_eq!(observers(&engine).await, 1);

    let pid = child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("iii observe exited")
        .unwrap();
    let stderr = rest(stderr).await;
    assert_eq!(status.code(), Some(143), "exited with {status}: {stderr}");
    assert_eq!(
        observers(&engine).await,
        0,
        "the observer outlived the command"
    );
}

/// A function nobody hosts: `iii observe` says it waits for a worker to register it, and
/// `--timeout-ms` still ends it with 0. The notice comes 2 s after the engine answered.
#[tokio::test(flavor = "multi_thread")]
async fn observe_waits_for_a_function_nobody_hosts() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let out = output(iii_observe(
        &engine.url,
        cwd.path(),
        &["cli-streams::nobody", "--timeout-ms", "5000"],
    ))
    .await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(text(&out.stdout), "");
    assert!(
        stderr.contains(
            "No worker hosts cli-streams::nobody in namespace default yet; \
             waiting for one to register it"
        ),
        "{stderr}"
    );
}

/// A reader that keeps stdout open and stops reading does not hold up the end: `--timeout-ms`
/// and SIGTERM end `iii observe` on time though its write into the full pipe never returns, and
/// the observer goes with it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn observe_ends_on_time_while_its_output_is_blocked() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    // One line far bigger than a pipe holds.
    let fill = "x".repeat(256 << 10);
    for (args, signal, code) in [
        (
            &["cli-streams::payload", "--timeout-ms", "4000"][..],
            false,
            0,
        ),
        (&["cli-streams::payload"][..], true, 143),
    ] {
        let mut child = iii_observe(&engine.url, cwd.path(), args).spawn().unwrap();
        let stderr = observing(&mut child).await;
        engine
            ._sdk
            .call(CallRequest::new(
                "cli-streams::payload",
                json!({ "fill": fill }),
            ))
            .await
            .unwrap();
        // One byte read says the line is being written; the rest stays unread and the write blocks.
        let mut unread = child.stdout.take().unwrap();
        let mut first = [0u8; 1];
        tokio::time::timeout(
            WAIT,
            tokio::io::AsyncReadExt::read_exact(&mut unread, &mut first),
        )
        .await
        .expect("the observation was written")
        .unwrap();
        if signal {
            let pid = child.id().unwrap().to_string();
            assert!(
                std::process::Command::new("kill")
                    .args(["-TERM", &pid])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let status = tokio::time::timeout(WAIT, child.wait())
            .await
            .expect("iii observe waited for a blocked write")
            .unwrap();
        let stderr = rest(stderr).await;
        assert_eq!(status.code(), Some(code), "exited with {status}: {stderr}");
        assert_eq!(
            observers(&engine).await,
            0,
            "the observer outlived the command"
        );
        drop(unread);
    }
}

/// `--timeout-ms` with a line still being written when the time runs out: the command exits on
/// time, removes its observer and writes whole JSON lines, the last one possibly cut off. A
/// reader that resumes within the grace gets that line finished, and with `--once` the command
/// then exits 0, not 124; a runner slow enough to resume after the grace sees it cut off. The
/// unit tests of `cli_observe` pin the drain itself and that the way out writes exactly what was
/// admitted.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn observe_writes_what_it_observed_before_the_timeout() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    // One line far bigger than a pipe holds.
    let fill = "x".repeat(256 << 10);
    for once in [false, true] {
        let mut args = vec!["cli-streams::payload", "--timeout-ms", "3000"];
        if once {
            args.push("--once");
        }
        let mut child = iii_observe(&engine.url, cwd.path(), &args).spawn().unwrap();
        let stderr = observing(&mut child).await;
        let call = |input: Value| {
            engine
                ._sdk
                .call(CallRequest::new("cli-streams::payload", input))
        };
        call(json!({ "fill": fill })).await.unwrap();
        // One byte read says the big line is being written; it blocks the rest.
        let mut stdout = child.stdout.take().unwrap();
        let mut first = [0u8; 1];
        tokio::time::timeout(
            WAIT,
            tokio::io::AsyncReadExt::read_exact(&mut stdout, &mut first),
        )
        .await
        .expect("the observation was written")
        .unwrap();
        for n in 0..3 {
            call(json!({ "n": n })).await.unwrap();
        }
        // The command disposes its observer at the deadline: resume reading once it is gone.
        tokio::time::timeout(WAIT, async {
            while observers(&engine).await > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the deadline disposed the observer");
        let mut rest_of_stdout = Vec::new();
        tokio::time::timeout(
            WAIT,
            tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut rest_of_stdout),
        )
        .await
        .expect("stdout ended")
        .unwrap();
        let status = tokio::time::timeout(WAIT, child.wait())
            .await
            .expect("iii observe exited")
            .unwrap();
        let stderr = rest(stderr).await;
        let mut written = first.to_vec();
        written.extend(rest_of_stdout);
        let written = text(&written);
        // What follows the last newline is a line cut off at the end of the grace.
        let whole = written.rsplit_once('\n').map_or("", |(whole, _)| whole);
        let lines: Vec<Value> = whole
            .lines()
            .map(|line| serde_json::from_str(line).expect("whole JSON lines"))
            .collect();
        let code = if once && lines.is_empty() { 124 } else { 0 };
        assert_eq!(
            status.code(),
            Some(code),
            "once={once}, exited with {status}: {stderr}"
        );
        let Some(first_line) = lines.first() else {
            continue;
        };
        assert_eq!(first_line["input"]["fill"], json!(fill), "once={once}");
        // Deliveries reach the sink in no fixed order, and a call's answer does not say its
        // observation reached the sink before the cutoff: each one at most once.
        let mut queued: Vec<u64> = lines[1..]
            .iter()
            .map(|line| line["input"]["n"].as_u64().expect("a queued call"))
            .collect();
        queued.sort();
        queued.dedup();
        assert_eq!(queued.len(), lines.len() - 1, "once={once}: {queued:?}");
        assert!(queued.iter().all(|n| *n < 3), "once={once}: {queued:?}");
        if once {
            assert!(queued.is_empty(), "{queued:?}");
        }
    }
}

/// stdout and stderr on one pipe whose reader stopped: a large observation fills it, and
/// `--once --timeout-ms` still exits 124 on time, its last message dropped instead of waited for.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn observe_ends_on_time_while_stderr_shares_its_blocked_stdout() {
    use std::io::BufRead;

    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    let mut command = iii_observe(
        &engine.url,
        cwd.path(),
        &["cli-streams::payload", "--once", "--timeout-ms", "3000"],
    );
    command.stdout(writer.try_clone().unwrap()).stderr(writer);
    let mut child = command.spawn().unwrap();
    drop(command);
    // Read up to the line that says the observer is active, then stop reading.
    let active = tokio::task::spawn_blocking(move || {
        let mut reader = std::io::BufReader::new(reader);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() > 0 && !line.starts_with("Observing") {
            line.clear();
        }
        (reader, line)
    });
    let (unread, line) = tokio::time::timeout(WAIT, active)
        .await
        .expect("the observer became active")
        .unwrap();
    assert!(line.starts_with("Observing cli-streams::payload"), "{line}");
    // One line far bigger than a pipe holds.
    engine
        ._sdk
        .call(CallRequest::new(
            "cli-streams::payload",
            json!({ "fill": "x".repeat(256 << 10) }),
        ))
        .await
        .unwrap();
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("iii observe waited for a blocked stderr")
        .unwrap();
    assert_eq!(status.code(), Some(124), "exited with {status}");
    drop(unread);
}

/// Calls that keep coming do not hold up `--timeout-ms`: the deadline is served while
/// observations wait to be printed, here for a reader slower than the calls.
#[tokio::test(flavor = "multi_thread")]
async fn observe_ends_on_time_while_calls_stream_in() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let mut child = iii_observe(
        &engine.url,
        cwd.path(),
        &["cli-streams::payload", "--timeout-ms", "3000"],
    )
    .spawn()
    .unwrap();
    let stderr = observing(&mut child).await;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let printed = tokio::spawn(async move {
        let mut printed = 0usize;
        while let Ok(Some(_)) = lines.next_line().await {
            printed += 1;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        printed
    });
    let calling = Arc::new(AtomicBool::new(true));
    let callers: Vec<_> = (0..16)
        .map(|_| {
            let sdk = engine._sdk.clone();
            let calling = calling.clone();
            tokio::spawn(async move {
                while calling.load(Ordering::SeqCst) {
                    let _ = sdk
                        .call(CallRequest::new("cli-streams::payload", json!({ "n": 1 })))
                        .await;
                    // The call runs in this process and may never wait: without this the
                    // callers hold every runtime thread and the deadline below never fires.
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    let status = tokio::time::timeout(WAIT, child.wait()).await;
    calling.store(false, Ordering::SeqCst);
    for caller in callers {
        caller.await.unwrap();
    }
    let status = status
        .expect("iii observe ran past its deadline while calls came in")
        .unwrap();
    let stderr = rest(stderr).await;
    assert_eq!(status.code(), Some(0), "exited with {status}: {stderr}");
    assert!(printed.await.unwrap() > 0, "nothing was observed");
}

/// A function that loses its last host: the observer waits for another one, and `iii observe`
/// says so again.
#[tokio::test(flavor = "multi_thread")]
async fn observe_says_again_that_it_waits_once_the_host_is_gone() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let host = register_worker(
        &engine.url,
        InitOptions {
            metadata: Some(WorkerMetadata {
                name: "cli-streams-leaving".to_string(),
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
    host.wait_until_registered(WAIT)
        .await
        .expect("engine reachable");
    let leaving = host.register_function(
        "cli-streams::leaving",
        RegisterFunction::new_async(|req: Value| async move { Ok::<_, Error>(req) }),
    );
    ready(&leaving).await;

    let mut child = iii_observe(
        &engine.url,
        cwd.path(),
        &["cli-streams::leaving", "--timeout-ms", "5000"],
    )
    .spawn()
    .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let line = tokio::time::timeout(WAIT, stderr.next_line())
        .await
        .expect("the observer became active")
        .unwrap()
        .unwrap_or_default();
    assert!(line.starts_with("Observing cli-streams::leaving"), "{line}");

    host.shutdown_async().await;
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("iii observe exited")
        .unwrap();
    let stderr = rest(stderr).await;
    assert_eq!(status.code(), Some(0), "exited with {status}: {stderr}");
    assert!(
        stderr.contains(
            "No worker hosts cli-streams::leaving in namespace default yet; \
             waiting for one to register it"
        ),
        "{stderr}"
    );
}

/// The first SIGTERM closes the streams, the function sees its writes fail and answers, and
/// `iii call` exits with that answer.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_first_signal_stops_the_function_and_waits_for_its_answer() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let mut command = iii_call(
        &engine.url,
        cwd.path(),
        &["cli-streams::ticks", "--print-result"],
    );
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = tokio::time::timeout(WAIT, lines.next_line())
        .await
        .expect("the function wrote")
        .unwrap();
    assert_eq!(first.as_deref(), Some("ready"));

    let pid = child.id().unwrap().to_string();
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(killed.success());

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
        engine.stopped.load(Ordering::SeqCst),
        "the function was not stopped"
    );
    let rest = rest.join("\n");
    assert!(rest.contains("\"stopped\": true"), "{rest}");
}

/// The first signal after the answer ends the call with 130 though its output is stuck: a write
/// into a pipe whose reader stopped reading is not waited for.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_signal_after_the_answer_does_not_wait_for_a_stuck_write() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let mut command = iii_call(&engine.url, cwd.path(), &["cli-streams::flood"]);
    // The stdout pipe stays open and is never read: it fills, and the copy blocks in its write.
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    // One byte read says the answer came and its stream is followed; the rest stays unread.
    let mut unread = child.stdout.take().unwrap();
    let mut first = [0u8; 1];
    tokio::time::timeout(
        WAIT,
        tokio::io::AsyncReadExt::read_exact(&mut unread, &mut first),
    )
    .await
    .expect("the result stream was followed")
    .unwrap();
    assert_eq!(&first, b"x");

    let pid = child.id().unwrap().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .unwrap()
            .success()
    );
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("iii call waited for the stuck write")
        .unwrap();
    assert_eq!(status.code(), Some(130));
}

/// A result stream that arrives after the first signal is cancelled too: the function answered a
/// stop with a stream it never closes, and `iii call` still exits with that answer.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn result_streams_after_a_stop_are_cancelled_too() {
    let engine = start().await;
    let cwd = tempfile::tempdir().unwrap();
    let mut command = iii_call(
        &engine.url,
        cwd.path(),
        &["cli-streams::endless", "--print-result"],
    );
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = tokio::time::timeout(WAIT, lines.next_line())
        .await
        .expect("the function wrote")
        .unwrap();
    assert_eq!(first.as_deref(), Some("ready"));

    let pid = child.id().unwrap().to_string();
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(killed.success());

    let mut rest = Vec::new();
    while let Some(line) = tokio::time::timeout(WAIT, lines.next_line())
        .await
        .expect("iii call kept following a result stream after the stop")
        .unwrap()
    {
        rest.push(line);
    }
    let status = tokio::time::timeout(WAIT, child.wait())
        .await
        .expect("iii call exited")
        .unwrap();
    assert!(status.success(), "exited with {status}");
    let rest = rest.join("\n");
    assert!(rest.contains("\"stopped\": true"), "{rest}");
}
