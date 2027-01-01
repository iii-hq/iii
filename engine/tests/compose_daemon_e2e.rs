//! The compose daemon against a real engine.
//!
//! Everything here goes over a real WebSocket into a real `WorkerManager`: a
//! daemon registers `compose::*` in its own namespace — `default` when it was
//! given no `--id` — and the test reaches it the same way an operator does.
//!
//! What is *not* covered here: a container that actually becomes ready. That
//! needs a child process which speaks the SDK, and there is no such fixture
//! binary yet. The readiness path is therefore exercised through its failure
//! side (a child that never registers), which is the side that has to roll back.

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use iii::engine::Engine;
use iii::workers::engine_fn::EngineFunctionsWorker;
use iii::workers::traits::Worker;
use iii::workers::worker::WorkerManager;
use iii_compose::{
    ComposeFile,
    daemon::{Daemon, EnginePolicy},
    fx::{Bench, boundary::SandboxChoice, error::FxError, list::Checked, report::Progress},
    remote,
};
use iii_sdk::protocol::CallRequest;
use iii_sdk::{Capture, InitOptions, RegisterFunction, Source, register_worker};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

/// Boots an engine with readiness and configuration services.
async fn spawn_engine() -> u16 {
    spawn_engine_with_configuration(true).await
}

/// Starts an isolated engine, optionally omitting configuration to exercise service failures.
async fn spawn_engine_with_configuration(configuration: bool) -> u16 {
    spawn_engine_with_configuration_in(configuration, None).await
}

async fn spawn_engine_with_configuration_in(
    configuration: bool,
    directory: Option<&std::path::Path>,
) -> u16 {
    spawn_engine_listening(configuration, directory, None).await
}

/// With `forbidden`, the listener has `rbac`: it exposes every function to one principal, except
/// those.
async fn spawn_engine_listening(
    configuration: bool,
    directory: Option<&std::path::Path>,
    forbidden: Option<&'static [&'static str]>,
) -> u16 {
    spawn_engine_with(configuration, directory, forbidden, None).await
}

/// `idle`: how long the engine waits for a client that sends nothing. `None`: its default.
async fn spawn_engine_that_waits(
    configuration: bool,
    directory: Option<&std::path::Path>,
    idle: Option<Duration>,
) -> u16 {
    spawn_engine_with(configuration, directory, None, idle).await
}

async fn spawn_engine_with(
    configuration: bool,
    directory: Option<&std::path::Path>,
    forbidden: Option<&'static [&'static str]>,
    idle: Option<Duration>,
) -> u16 {
    iii::workers::observability::metrics::ensure_default_meter();

    let probe = TcpListener::bind("127.0.0.1:0").await.expect("bind probe");
    let port = probe.local_addr().expect("local_addr").port();
    drop(probe);

    let engine = Arc::new(Engine::new());
    let engine_fn = EngineFunctionsWorker::create(engine.clone(), None)
        .await
        .expect("create EngineFunctionsWorker");
    engine_fn
        .initialize()
        .await
        .expect("initialize EngineFunctionsWorker");
    engine_fn.register_functions(engine.clone());

    if configuration {
        use iii::workers::configuration::{ConfigurationWorker, adapters::fs::FsAdapter};
        let directory = directory
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| {
                std::path::PathBuf::from(std::env::var_os("III_COMPOSE_STATE_DIR").unwrap())
                    .join(format!("configuration-{}", uuid::Uuid::new_v4()))
            });
        let adapter = FsAdapter::new(Some(json!({ "directory": directory })))
            .await
            .expect("configuration adapter");
        let worker = ConfigurationWorker::for_test(engine.clone(), Arc::new(adapter));
        worker.initialize().await.expect("configuration worker");
        worker.register_functions(engine.clone());
    }

    let mut listener = json!({ "port": port, "host": "127.0.0.1" });
    if let Some(idle) = idle {
        listener["idle_timeout_ms"] = json!(idle.as_millis() as u64);
    }
    if let Some(forbidden) = forbidden {
        use iii::engine::{EngineTrait, Handler, RegisterFunctionRequest};
        engine.register_function_handler(
            RegisterFunctionRequest {
                function_id: "test::auth".into(),
                description: None,
                request_format: None,
                response_format: None,
                metadata: None,
            },
            Handler::new(move |_: Value| async move {
                iii::function::FunctionResult::Success(Some(json!({
                    "context": { "project": "one" },
                    // The namespaces the take-over tests run their projects in.
                    "namespaces": {
                        "default": ["*"],
                        "take-over-rbac": ["*"],
                        "take-over-refused": ["*"],
                        "take-over-no-list": ["*"],
                    },
                    "forbidden_functions": forbidden,
                })))
            }),
        );
        listener["rbac"] = json!({
            "auth_function_id": "test::auth",
            "expose_functions": ["match(\"*\")"],
        });
    }
    let manager = WorkerManager::create(engine.clone(), Some(listener))
        .await
        .expect("create WorkerManager");

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    manager
        .start_background_tasks(shutdown_rx, shutdown_tx)
        .await
        .expect("start WorkerManager");

    port
}

/// Writes a compose project into `dir` and returns its path.
fn project(dir: &std::path::Path, compose: &str, workers: &[&str]) -> std::path::PathBuf {
    for worker in workers {
        std::fs::create_dir_all(dir.join("workers").join(worker)).expect("worker dir");
    }
    let path = dir.join("worker-compose.yaml");
    std::fs::write(&path, compose).expect("write compose");
    ComposeFile::load(&path).expect("compose should parse");
    path
}

/// Inspect actual adapter persistence, independently of the active GET value.
fn saved_configuration(storage: &std::path::Path, id: &str) -> Value {
    let bytes = std::fs::read(storage.join(format!("{id}.yaml"))).unwrap();
    serde_yaml::from_slice(&bytes).unwrap()
}

/// Calls a `compose::*` function the way an operator does: in `default`, with
/// the project named in the payload.
async fn call(port: u16, function: &str, payload: Value) -> Result<Value, String> {
    call_in(port, None, function, payload).await
}

/// The same call, addressed to one daemon by name.
///
/// This is how an operator reaches a specific machine: `compose::*` lives in
/// the daemon's own namespace, so a bare call resolves in `default` and a
/// named one resolves nowhere else.
async fn call_in(
    port: u16,
    namespace: Option<&str>,
    function: &str,
    payload: Value,
) -> Result<Value, String> {
    call_raw(port, namespace, function, payload)
        .await
        .map_err(|err| err.to_string())
}

/// The same call, with the error as the SDK gives it, so a test can read its
/// code and its stacktrace. The caller is a worker client, as `iii call` is:
/// the engine adds its `_caller_worker_id` to the payload.
async fn call_raw(
    port: u16,
    namespace: Option<&str>,
    function: &str,
    payload: Value,
) -> Result<Value, iii_sdk::Error> {
    call_for(port, namespace, function, payload, 30_000).await
}

/// [`call_raw`], with the time that the caller waits.
async fn call_for(
    port: u16,
    namespace: Option<&str>,
    function: &str,
    payload: Value,
    timeout_ms: u64,
) -> Result<Value, iii_sdk::Error> {
    let client = register_worker(
        &format!("ws://127.0.0.1:{port}"),
        InitOptions {
            metadata: Some(iii_sdk::iii::WorkerMetadata {
                name: format!("test-caller-{}", uuid::Uuid::new_v4()),
                ..Default::default()
            }),
            ..Default::default()
        },
    );

    let request = CallRequest {
        function_id: function.to_string(),
        payload,
        action: None,
        timeout_ms: Some(timeout_ms),
    };
    let result = match namespace {
        Some(namespace) => client.call(request.namespace(namespace)).await,
        None => client.call(request).await,
    };
    client.shutdown_async().await;

    result
}

/// Keeps daemon state out of the developer's home directory.
///
/// The variable is process-wide and cargo runs tests in threads, so it is set
/// exactly once for the whole binary; tests stay isolated by using distinct
/// project ids, which are the subdirectory under this root.
fn isolate_state() {
    static ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let root = tempfile::tempdir().expect("state root");
        // SAFETY: `get_or_init` runs this once and serialises the callers, so
        // the write happens a single time rather than on every call — which is
        // what the comment above claimed and the code did not do.
        unsafe { std::env::set_var("III_COMPOSE_STATE_DIR", root.path()) };
        root
    });
}

async fn start_daemon(port: u16) -> Arc<Daemon> {
    start_daemon_named(port, iii_compose::namespace::DEFAULT_NAMESPACE).await
}

/// A daemon with an explicit identity, for the tests that need two of them.
///
/// The id is the namespace it answers in, so two daemons here are two
/// machines: distinct ids coexist, and the same id twice is the collision that
/// must be refused.
async fn start_daemon_named(port: u16, daemon_namespace: &str) -> Arc<Daemon> {
    let daemon = Daemon::start(
        format!("ws://127.0.0.1:{port}"),
        daemon_namespace.to_string(),
        None,
        iii_compose::daemon::EnginePolicy::External,
    );
    remote::register(&daemon);
    // The SDK flushes registrations after the namespace announce; give the
    // round trip a moment before the first call.
    tokio::time::sleep(Duration::from_millis(600)).await;
    daemon
}

/// Registers the readiness identity for a test child process.
fn register_test_worker(port: u16, namespace: &str, name: &str) -> iii_sdk::IIIClient {
    let mut metadata = iii_sdk::iii::WorkerMetadata {
        name: name.to_string(),
        ..Default::default()
    };
    metadata.namespace = Some(namespace.to_string());

    register_worker(
        &format!("ws://127.0.0.1:{port}"),
        InitOptions {
            metadata: Some(metadata),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        },
    )
}

/// Waits until every child has crossed an explicit process-start barrier.
async fn wait_for_start_markers(paths: &[&std::path::Path]) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if paths.iter().all(|path| path.exists()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("children did not reach their start barriers");
}

/// Waits until a child has recorded at least `wanted` incarnations.
///
/// One line per start, so the count is how many times the supervisor has
/// spawned the container rather than how many times it crashed.
async fn wait_for_attempts(path: &std::path::Path, wanted: usize) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let seen = std::fs::read_to_string(path)
                .map(|text| text.lines().count())
                .unwrap_or(0);
            if seen >= wanted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} did not reach {wanted} starts", path.display()));
}

/// Waits until `compose::status` reports a container in `wanted`.
///
/// The engine seeing a registration and compose having recorded the container
/// as ready are two different facts, and a supervised restart is where they
/// come apart: the replacement registers a moment before the start that is
/// waiting on it returns.
async fn wait_for_container_state(port: u16, file: &std::path::Path, key: &str, wanted: &str) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = match call(
                port,
                "compose::status",
                json!({ "file": file.to_str().unwrap() }),
            )
            .await
            {
                Ok(status) => status,
                // A supervised restart still holds the project: ask again.
                Err(error) if error.contains("PROJECT_BUSY") => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                Err(error) => panic!("compose::status should answer: {error}"),
            };
            let seen = status["containers"]
                .as_array()
                .and_then(|containers| {
                    containers
                        .iter()
                        .find(|container| container["container"] == key)
                })
                .map(|container| container["state"].clone());
            if seen.as_ref().and_then(|state| state.as_str()) == Some(wanted) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{key} did not reach state {wanted}"));
}

/// Waits for the engine to observe a worker registration or its removal.
async fn wait_for_worker_state(daemon: &Daemon, namespace: &str, name: &str, registered: bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if daemon.engine().is_registered(namespace, name).await.ok() == Some(registered) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("worker {namespace}/{name} did not reach registered={registered}"));
}

async fn wait_for_operation(port: u16, namespace: Option<&str>, operation_id: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let snapshot = call_in(
                port,
                namespace,
                "compose::operation",
                json!({ "operation_id": operation_id }),
            )
            .await
            .expect("compose::operation should answer");
            if snapshot["status"] != "running" {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("operation {operation_id} did not finish"))
}

fn operation_containers(operation: &Value) -> Vec<&str> {
    let mut names = operation["containers"]
        .as_array()
        .expect("operation should report containers")
        .iter()
        .map(|container| {
            container["container"]
                .as_str()
                .expect("container result should have a name")
        })
        .collect::<Vec<_>>();
    names.sort_unstable();
    names
}

const TWO_WORKERS: &str = r#"
namespace: orders
startup_timeout: 2s
stop_timeout: 1s
required_default: true
containers:
  database:
    worker: path://./workers/database
    scripts:
      run: "sleep 30"
  api:
    worker: path://./workers/api
    start_after: [database]
    scripts:
      run: "sleep 30"
"#;

/// The same project under another name, so two of them can be held at once
/// without their workers competing for one namespace.
const ONE_WORKER: &str = r#"
namespace: billing
startup_timeout: 2s
stop_timeout: 1s
containers:
  ledger:
    worker: path://./workers/ledger
    scripts:
      run: "sleep 30"
"#;

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_serves_compose_functions_in_the_default_namespace() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    // `default` is where an operator's `iii call` lands with no namespace
    // flag, which is the whole point of moving the control surface here: the
    // namespace goes back to being the workers' address.
    let listed = call(port, "compose::list", json!({}))
        .await
        .expect("compose::list should answer in default");

    assert_eq!(listed["daemon"], "compose");
    assert_eq!(
        listed["projects"],
        json!([]),
        "a daemon that has just started holds nothing"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_introspection_is_callable_and_matches_engine_metadata() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let schema = call(
        port,
        "compose::schema",
        json!({ "function_id": "compose::up" }),
    )
    .await
    .expect("compose::schema should answer");
    let schemas = schema["schemas"].as_array().expect("schemas array");
    assert_eq!(schemas.len(), 1, "the filter returns one entry: {schema}");
    assert_eq!(schemas[0]["function_id"], "compose::up");
    assert!(schemas[0]["request"]["properties"]["file"].is_object());
    assert!(schemas[0]["response"]["properties"]["changed"].is_object());
    assert!(schemas[0]["response"]["properties"]["containers"].is_null());
    assert_eq!(schemas[0]["default_timeout_ms"], 600_000);
    assert_eq!(schemas[0]["idempotent"], true);

    let info = call(
        port,
        "engine::functions::info",
        json!({ "function_id": "compose::up" }),
    )
    .await
    .expect("engine::functions::info should find compose::up");
    assert_eq!(info["request_schema"], schemas[0]["request"]);
    assert_eq!(info["response_schema"], schemas[0]["response"]);
    assert_eq!(info["metadata"]["default_timeout_ms"], 600_000);

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_scoped_call_uses_the_daemons_default_file() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    // Engine integration tests run from `engine/`, whose canonical Compose
    // fixture now owns an engine. A bare project-scoped call must find that
    // default file. Because this particular daemon is attached to an external
    // engine, the ownership guard then rejects the managed file.
    let error = call(port, "compose::down", json!({}))
        .await
        .expect_err("an external daemon must not load a managed engine file");

    assert!(
        error.contains("ENGINE_SECTION_REQUIRES_MANAGED_START"),
        "unexpected: {error}"
    );
    assert!(
        error.contains("worker-compose.yaml") && error.contains("without --engine"),
        "the way out is named: {error}"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_is_not_there_is_said_so() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    // A mistyped project used to be an id nobody had bound, which quietly
    // became an empty project reporting "nothing to stop" — success for a
    // command that did nothing. A mistyped *file* cannot: it has to exist.
    let error = call(
        port,
        "compose::down",
        json!({ "file": "/nowhere/worker-compose.yaml" }),
    )
    .await
    .expect_err("a file nobody can read is not a project");

    assert!(error.contains("/nowhere"), "it names the file: {error}");

    daemon.shutdown().await;
}

/// Every function of the daemon takes the payload as the engine delivers it,
/// with `_caller_worker_id`. A request that does not decode answers with the
/// function's code and no stacktrace; the strict `fx::allowed_effects` request still
/// refuses a real unknown field.
#[tokio::test(flavor = "multi_thread")]
async fn functions_take_the_engine_caller_field_and_refuse_bad_requests_without_a_stacktrace() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    iii_compose::fx::register(&daemon);
    iii_compose::fx::generate::register(&daemon);
    iii_compose::fx::allowed_effects::register(&daemon);
    tokio::time::sleep(Duration::from_millis(600)).await;

    let dir = tempfile::tempdir().unwrap();
    let file = project(
        dir.path(),
        "containers:\n  api:\n    worker: path://./workers/api\n",
        &["api"],
    );
    let file = file.to_str().unwrap();

    let allowed_effects = call_raw(port, None, "fx::allowed_effects", json!({ "file": file }))
        .await
        .expect("fx::allowed_effects takes the engine's caller field");
    assert_eq!(
        allowed_effects["workers"][0]["container"], "api",
        "{allowed_effects}"
    );
    let allowed_effects = call_raw(
        port,
        None,
        "fx::allowed_effects",
        json!({ "file": file, "container": "api" }),
    )
    .await
    .expect("fx::allowed_effects with a container");
    assert_eq!(
        allowed_effects["workers"].as_array().map(Vec::len),
        Some(1),
        "{allowed_effects}"
    );

    for (function, payload, code, needle) in [
        (
            "fx::allowed_effects",
            json!({ "fil": file }),
            "FX_BAD_REQUEST",
            "unknown field `fil`",
        ),
        (
            "fx::allowed_effects",
            json!({ "container": 42 }),
            "FX_BAD_REQUEST",
            "invalid type",
        ),
        (
            "fx::check",
            json!({ "verify": "maybe" }),
            "FX_BAD_REQUEST",
            "invalid type",
        ),
        (
            "fx::generate",
            json!({ "verify": "maybe" }),
            "FX_BAD_REQUEST",
            "invalid type",
        ),
        (
            "compose::ps",
            json!({ "tail": "abc" }),
            "INVALID_REQUEST",
            "invalid type",
        ),
    ] {
        match call_raw(port, None, function, payload.clone()).await {
            Err(iii_sdk::Error::Remote {
                code: sent,
                message,
                stacktrace,
                ..
            }) => {
                assert_eq!(sent, code, "{function} {payload}: {message}");
                assert!(
                    message.starts_with(&format!("the request of {function} is not valid: ")),
                    "{function}: {message}"
                );
                assert!(message.contains(needle), "{function}: {message}");
                assert_eq!(stacktrace, None, "{function}: {message}");
            }
            other => panic!("{function} {payload}: {other:?}"),
        }
    }

    daemon.shutdown().await;
}

/// A bench that does what the name of the folder says.
#[derive(Clone)]
struct ByName {
    entered: Arc<Semaphore>,
    /// Lets the check of `held` go.
    go: Arc<Mutex<mpsc::Receiver<()>>>,
    /// The check of `waits` was dropped.
    ended: Arc<Semaphore>,
}

impl ByName {
    fn new() -> (ByName, mpsc::Sender<()>) {
        let (sender, go) = mpsc::channel();
        let bench = ByName {
            entered: Arc::new(Semaphore::new(0)),
            go: Arc::new(Mutex::new(go)),
            ended: Arc::new(Semaphore::new(0)),
        };
        (bench, sender)
    }
}

impl Bench for ByName {
    async fn check(
        &self,
        folder: &std::path::Path,
        _: Option<&std::path::Path>,
        _: SandboxChoice,
        _: &Progress,
    ) -> Result<Checked, FxError> {
        struct Ended(Arc<Semaphore>);
        impl Drop for Ended {
            fn drop(&mut self) {
                self.0.add_permits(1);
            }
        }
        match folder.file_name().and_then(std::ffi::OsStr::to_str) {
            Some("held") => {
                self.entered.add_permits(1);
                let limit = Duration::from_secs(120);
                let _ = self.go.lock().expect("go").recv_timeout(limit);
            }
            Some("waits") => {
                let _ended = Ended(self.ended.clone());
                self.entered.add_permits(1);
                std::future::pending::<()>().await;
            }
            Some("panics") => panic!("a test of a panic"),
            _ => {}
        }
        Err(FxError::bad("the end of the check"))
    }
}

async fn taken(semaphore: &Semaphore) {
    let limit = Duration::from_secs(60);
    let permit = tokio::time::timeout(limit, semaphore.acquire()).await;
    permit.expect("in time").expect("open").forget();
}

/// The folder `name` of a worker, in `root`.
fn worker_named(root: &std::path::Path, name: &str) -> Value {
    let folder = root.join(name);
    std::fs::create_dir_all(&folder).expect("folder");
    std::fs::write(folder.join("iii.worker.yaml"), format!("name: {name}\n")).expect("manifest");
    json!({ "path": folder, "operation_id": format!("check-{name}") })
}

/// The engine waits two seconds for a silent client.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_step_of_a_check_does_not_stop_the_daemon() {
    long_step(Duration::from_secs(2), Duration::from_secs(6)).await;
}

/// The engine waits without end, and the client of the daemon has its own limit: it leaves a
/// connection that gave it no frame for 60 seconds, and a held thread reads none.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "it takes more than a minute"]
async fn a_step_longer_than_the_limit_of_the_client_does_not_stop_the_daemon() {
    long_step(Duration::ZERO, Duration::from_secs(70)).await;
}

/// A step of a check that holds its thread for `step`, as the end of the check of a large worker:
/// the daemon stays connected, answers other calls and makes another check, and the caller gets
/// the end of its check. `idle`: how long the engine waits for a silent client.
async fn long_step(idle: Duration, step: Duration) {
    isolate_state();
    let port = spawn_engine_that_waits(true, None, Some(idle)).await;
    let daemon = start_daemon(port).await;
    let (bench, go) = ByName::new();
    iii_compose::fx::register_with(&daemon, bench.clone());
    tokio::time::sleep(Duration::from_millis(600)).await;
    let root = tempfile::tempdir().expect("root");
    let check = |name: &str| call(port, "fx::check", worker_named(root.path(), name));

    let request = worker_named(root.path(), "held");
    let held = tokio::spawn(call_for(port, None, "fx::check", request, 180_000));
    taken(&bench.entered).await;
    tokio::time::sleep(step).await;
    call(port, "compose::list", json!({}))
        .await
        .expect("the daemon answers in the long step");
    for (name, end) in [
        ("other", "the end of the check"),
        ("panics", "the check stopped on a panic"),
    ] {
        let error = check(name).await.expect_err("the bench fails");
        assert!(error.contains(end), "{name}: {error}");
    }
    assert!(!held.is_finished(), "the first check is in its long step");
    go.send(()).expect("the check waits");
    let error = held.await.expect("a call").expect_err("the bench fails");
    let error = error.to_string();
    assert!(error.contains("the end of the check"), "{error}");

    daemon.shutdown().await;
}

/// `compose::cancel` and the stop of the daemon drop the check, and with it its VMs.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_and_the_stop_of_the_daemon_end_a_check() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let (bench, _go) = ByName::new();
    iii_compose::fx::register_with(&daemon, bench.clone());
    tokio::time::sleep(Duration::from_millis(600)).await;
    let root = tempfile::tempdir().expect("root");
    let request = worker_named(root.path(), "waits");

    let check = tokio::spawn(call(port, "fx::check", request.clone()));
    taken(&bench.entered).await;
    let id = json!({ "operation_id": request["operation_id"] });
    call(port, "compose::cancel", id).await.expect("a cancel");
    let error = check.await.expect("a call").expect_err("cancelled");
    assert!(error.contains("operation cancelled"), "{error}");
    taken(&bench.ended).await;

    let mut request = request;
    request["operation_id"] = json!("check-again");
    let check = tokio::spawn(call(port, "fx::check", request));
    taken(&bench.entered).await;
    daemon.shutdown().await;
    taken(&bench.ended).await;
    check.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn one_daemon_holds_several_projects_at_once() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let orders = project(first.path(), TWO_WORKERS, &["database", "api"]);
    let billing = project(second.path(), ONE_WORKER, &["ledger"]);

    for (id, file) in [("shop", &orders), ("books", &billing)] {
        call(
            port,
            "compose::status",
            json!({ "file": file.to_str().unwrap() }),
        )
        .await
        .unwrap_or_else(|err| panic!("status should load {id}: {err}"));
    }

    let listed = call(port, "compose::list", json!({}))
        .await
        .expect("compose::list should answer");
    let projects = listed["projects"].as_array().expect("projects");

    assert_eq!(projects.len(), 2, "both projects are held: {listed}");
    // Each keeps its own namespace, taken from `name:` and never from the id:
    // the id addresses the project, the namespace addresses its workers.
    let namespaces: Vec<&str> = projects
        .iter()
        .map(|p| p["namespace"].as_str().unwrap())
        .collect();
    assert!(namespaces.contains(&"orders"), "{listed}");
    assert!(namespaces.contains(&"billing"), "{listed}");

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn status_reports_local_as_the_version_of_a_path_worker() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let file = project(tmp.path(), ONE_WORKER, &["ledger"]);
    let status = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("compose::status should answer");

    assert_eq!(status["containers"][0]["version"], "local", "{status}");

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn validating_a_file_does_not_take_the_project_on() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let file = project(tmp.path(), TWO_WORKERS, &["database", "api"]);

    let report = call(
        port,
        "compose::validate",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("validate should answer for a file it was handed");
    assert_eq!(report["namespace"], "orders");
    assert_eq!(report["start_order"], json!(["database", "api"]));

    // Validation is a question, not a decision. Holding the project would bind
    // the id to this path and put durable state behind it — so a CI job that
    // only ever validates would leave a daemon owning what it checked.
    let listed = call(port, "compose::list", json!({}))
        .await
        .expect("compose::list should answer");
    assert_eq!(
        listed["projects"],
        json!([]),
        "validate must hold nothing: {listed}"
    );

    daemon.shutdown().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn configured_add_writes_settings_runs_hooks_and_starts_a_failed_worker_again() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let tmp = tempfile::tempdir().unwrap();
    let file = project(
        tmp.path(),
        "containers:\n  api:\n    worker: path://./workers/api\n",
        &["api"],
    );
    let workers: Vec<iii_compose::edit::WorkerInput> = serde_json::from_value(serde_json::json!([{
        "worker": "./workers/api",
        "working_dir": ".",
        "scripts": {"pre_run": "printf '%s\\n' \"$MODE\" >> hook-output", "run": "exit 1"},
        "environment": {"MODE": "dev"},
        "config_override": {"port": 3000},
        "startup_timeout": "1s"
    }]))
    .unwrap();
    // The child exits by design. A failed start retains the requested file edit.
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        daemon.add_configured(Some(&file), &workers, "configured-add".to_string()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(serde_json::to_value(outcome).unwrap()["changed"], true);
    let initial_hooks = std::fs::read_to_string(tmp.path().join("hook-output")).unwrap();
    assert!(!initial_hooks.is_empty());
    assert!(initial_hooks.lines().all(|mode| mode == "dev"));
    let once = std::fs::read_to_string(&file).unwrap();
    // The same add leaves the file as it is. `api` is declared but does not run, so the add
    // starts it again as `compose::up container=api` would: its hook runs once more, with the
    // same settings, and it fails again, as a worker that is not required. That start changed
    // the project, failed or not.
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        daemon.add_configured(Some(&file), &workers, "same-add".to_string()),
    )
    .await
    .unwrap()
    .unwrap();
    let outcome = serde_json::to_value(outcome).unwrap();
    assert_eq!(outcome["changed"], true, "{outcome}");
    assert_eq!(outcome["status"], "ok", "{outcome}");
    assert_eq!(
        outcome["not_required_failures"],
        serde_json::json!(["api"]),
        "{outcome}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), once);
    let retried_hooks = std::fs::read_to_string(tmp.path().join("hook-output")).unwrap();
    let retried = retried_hooks.strip_prefix(&initial_hooks).unwrap();
    assert!(!retried.is_empty(), "{retried_hooks}");
    assert!(retried.lines().all(|mode| mode == "dev"), "{retried_hooks}");

    let mut changed = workers;
    if let iii_compose::edit::WorkerInput::Definition(fields) = &mut changed[0] {
        fields.insert(
            "environment".to_string(),
            serde_json::json!({"MODE": "prod"}),
        );
    }
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        daemon.add_configured(Some(&file), &changed, "changed-add".to_string()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(serde_json::to_value(outcome).unwrap()["changed"], true);
    let final_hooks = std::fs::read_to_string(tmp.path().join("hook-output")).unwrap();
    let changed_hooks = final_hooks.strip_prefix(&retried_hooks).unwrap();
    assert!(!changed_hooks.is_empty());
    assert!(changed_hooks.lines().all(|mode| mode == "prod"));
    daemon.shutdown().await;
}

/// The same add of a worker that runs changes nothing: not the file, not the worker, and its
/// hook does not run again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn configured_add_of_a_running_worker_is_idempotent() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let tmp = tempfile::tempdir().unwrap();
    let started = tmp.path().join("started");
    let file = project(
        tmp.path(),
        "namespace: idempotent\nstartup_timeout: 10s\nstop_timeout: 100ms\ncontainers:\n  api:\n    worker: path://./workers/api\n",
        &["api"],
    );
    let workers: Vec<iii_compose::edit::WorkerInput> = serde_json::from_value(serde_json::json!([{
        "worker": "./workers/api",
        "working_dir": ".",
        "scripts": {
            "pre_run": "printf '%s\\n' \"$MODE\" >> hook-output",
            "run": "echo started >> started && sleep 30"
        },
        "environment": {"MODE": "dev"}
    }]))
    .unwrap();
    let add = daemon.add_configured(Some(&file), &workers, "first-add".to_string());
    let ready = async {
        wait_for_start_markers(&[started.as_path()]).await;
        register_test_worker(port, "idempotent", "api")
    };
    let (outcome, api) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        tokio::join!(add, ready)
    })
    .await
    .unwrap();
    let outcome = serde_json::to_value(outcome.unwrap()).unwrap();
    assert_eq!(outcome["changed"], true, "{outcome}");
    assert_eq!(outcome["status"], "ok", "{outcome}");
    let once = std::fs::read_to_string(&file).unwrap();
    let hooks = std::fs::read_to_string(tmp.path().join("hook-output")).unwrap();
    assert_eq!(hooks, "dev\n");

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        daemon.add_configured(Some(&file), &workers, "same-add".to_string()),
    )
    .await
    .unwrap()
    .unwrap();
    let outcome = serde_json::to_value(outcome).unwrap();
    assert_eq!(outcome["changed"], false, "{outcome}");
    assert_eq!(outcome["status"], "ok", "{outcome}");
    assert!(outcome.get("not_required_failures").is_none(), "{outcome}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), once);
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("hook-output")).unwrap(),
        hooks
    );
    assert_eq!(std::fs::read_to_string(&started).unwrap(), "started\n");

    api.shutdown_async().await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn add_edits_several_workers_and_reconciles_the_project_once() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let existing_started = tmp.path().join("workers/existing/started");
    let database_started = tmp.path().join("workers/database/started");
    let web_started = tmp.path().join("workers/web/started");
    let file = project(
        tmp.path(),
        r#"
namespace: addition
startup_timeout: 3s
stop_timeout: 100ms
containers:
  existing:
    worker: path://./workers/existing
    scripts:
      run: "echo started >> started && sleep 30"
"#,
        &["existing", "database", "web"],
    );
    for worker in ["database", "web"] {
        std::fs::write(
            tmp.path()
                .join("workers")
                .join(worker)
                .join("iii.worker.yaml"),
            "scripts:\n  start: \"echo started >> started && sleep 30\"\n",
        )
        .expect("write worker manifest");
    }

    let add = call(
        port,
        "compose::add",
        json!({
            "file": file.to_str().unwrap(),
            "workers": [{
                "worker": "./workers/database",
                "start_after": ["existing"],
                "scripts": {"pre_run": "printf '%s' \"$MODE\" > mode"},
                "environment": {"MODE": "dev"},
                "config_override": {"port": 3000}
            }, "./workers/web"],
        }),
    );
    let ready = async {
        wait_for_start_markers(&[existing_started.as_path(), web_started.as_path()]).await;
        let existing = register_test_worker(port, "addition", "existing");
        let web = register_test_worker(port, "addition", "web");
        for worker in ["existing", "web"] {
            wait_for_worker_state(&daemon, "addition", worker, true).await;
        }
        wait_for_start_markers(&[database_started.as_path()]).await;
        let database = register_test_worker(port, "addition", "database");
        wait_for_worker_state(&daemon, "addition", "database", true).await;
        (existing, database, web)
    };
    let (result, (existing, database, web)) = tokio::join!(add, ready);
    let result = result.expect("compose::add should answer");

    assert_eq!(result["status"], "accepted", "{result}");
    assert_eq!(result["requested"], 2, "{result}");
    let operation_id = result["operation_id"]
        .as_str()
        .expect("accepted add should name its operation");
    for internal in ["containers", "down", "restarted", "up", "changed"] {
        assert!(
            result.get(internal).is_none(),
            "mutation leaked {internal}: {result}"
        );
    }
    let operation = wait_for_operation(port, None, operation_id).await;
    assert_eq!(operation["status"], "succeeded", "{operation}");
    let status = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("status after add");
    assert_eq!(
        operation_containers(&status),
        vec!["database", "existing", "web"],
        "status did not report the complete edited worker set: {status}"
    );

    let edited = std::fs::read_to_string(&file).expect("read edited compose file");
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("workers/database/mode")).unwrap(),
        "dev"
    );
    let delivered = call(
        port,
        "configuration::get",
        json!({"id": "addition-database", "raw": true}),
    )
    .await
    .unwrap()["value"]
        .clone();
    assert_eq!(delivered, json!({"port": 3000}));
    for worker in ["database", "web"] {
        assert_eq!(
            edited.matches(&format!("  {worker}:\n")).count(),
            1,
            "worker should be declared once: {edited}"
        );
    }
    for marker in [&existing_started, &database_started, &web_started] {
        let starts = std::fs::read_to_string(marker).expect("read start count");
        assert_eq!(
            starts.lines().count(),
            1,
            "the batch should restart the project once: {starts}"
        );
    }

    existing.shutdown_async().await;
    database.shutdown_async().await;
    web.shutdown_async().await;
    daemon.shutdown().await;
}

/// A project whose `existing` worker starts with the first reconciliation, as a project an
/// operator adds to does: its start marks `workers/existing/started`.
#[cfg(unix)]
fn drawn_compose(namespace: &str) -> String {
    format!(
        "namespace: {namespace}\nstartup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  existing:\n    worker: path://./workers/existing\n    scripts:\n      run: \"echo started >> started && sleep 30\"\n"
    )
}

/// `iii call` with `args`, as an operator runs it against the test engine. Its standard error is a
/// pipe here, so `compose::add` draws one line per change.
#[cfg(unix)]
fn iii_call(port: u16, args: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_iii"));
    command
        .arg("call")
        .args(args)
        .args(["--engine", &format!("ws://127.0.0.1:{port}")])
        .env_remove("III_URL")
        .env_remove("III_CALL_DEFAULTS")
        .env_remove("III_NAMESPACE")
        .env("III_TELEMETRY_ENABLED", "false")
        .kill_on_drop(true);
    command
}

// These run their workers' scripts through `sh`: `sleep` and `echo >>` are Unix shell.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn iii_call_draws_an_add_into_its_stderr_and_answers_once_it_finished() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let tmp = tempfile::tempdir().unwrap();
    let existing_started = tmp.path().join("workers/existing/started");
    let started = tmp.path().join("workers/web/started");
    let file = project(tmp.path(), &drawn_compose("drawn"), &["existing", "web"]);
    std::fs::write(
        tmp.path().join("workers/web/iii.worker.yaml"),
        "scripts:\n  start: \"echo started >> started && sleep 30\"\n",
    )
    .unwrap();

    let file_arg = format!("file={}", file.display());
    let add = iii_call(port, &["compose::add", &file_arg, "worker=./workers/web"]).output();
    let ready = async {
        wait_for_start_markers(&[existing_started.as_path(), started.as_path()]).await;
        (
            register_test_worker(port, "drawn", "existing"),
            register_test_worker(port, "drawn", "web"),
        )
    };
    let (output, (existing, web)) =
        tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(add, ready) })
            .await
            .expect("iii call compose::add ended");
    let output = output.expect("iii call ran");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    assert!(
        output.stdout.is_empty(),
        "the result is printed only with --print-result"
    );
    assert!(
        !stderr.contains('\x1b'),
        "a pipe gets no escape sequence: {stderr:?}"
    );
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.first(), Some(&"adding 1 worker"), "{stderr}");
    assert!(lines.contains(&"web: starting worker"), "{stderr}");
    assert!(
        lines.iter().any(|line| line.starts_with("web: ready (")),
        "{stderr}"
    );
    assert!(
        lines
            .last()
            .is_some_and(|line| line.starts_with("✓ all requested workers are ready (")),
        "{stderr}"
    );
    assert!(
        std::fs::read_to_string(&file).unwrap().contains("  web:\n"),
        "the add edited the file"
    );

    existing.shutdown_async().await;
    web.shutdown_async().await;
    daemon.shutdown().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn iii_call_exits_with_1_when_a_drawn_add_fails() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let tmp = tempfile::tempdir().unwrap();
    let existing_started = tmp.path().join("workers/existing/started");
    let file = project(
        tmp.path(),
        &drawn_compose("drawn-failure"),
        &["existing", "broken"],
    );

    let file_arg = format!("file={}", file.display());
    let workers = json!({
        "workers": [{
            "worker": "./workers/broken",
            // Required: a worker that is not only leaves the add partial, and exits 0.
            "required": true,
            "scripts": { "run": "exit 1" },
            "startup_timeout": "1s",
        }]
    })
    .to_string();
    let add = iii_call(port, &["compose::add", &file_arg, "--json", &workers]).output();
    let ready = async {
        wait_for_start_markers(&[existing_started.as_path()]).await;
        register_test_worker(port, "drawn-failure", "existing")
    };
    let (output, existing) =
        tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(add, ready) })
            .await
            .expect("iii call compose::add ended");
    let output = output.expect("iii call ran");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("broken: failed: ")),
        "{stderr}"
    );
    assert!(
        stderr.contains("✗ one or more workers failed ("),
        "{stderr}"
    );
    let error = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Error: "))
        .expect("iii call reports the failure");
    let error: Value = serde_json::from_str(error).expect("one line of JSON in a pipe");
    assert!(
        error["code"].as_str().is_some_and(|code| !code.is_empty()),
        "{error}"
    );
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("one or more workers failed")),
        "{error}"
    );

    existing.shutdown_async().await;
    daemon.shutdown().await;
}

/// Runs `iii call` and returns its output, within the time an e2e allows.
#[cfg(unix)]
async fn run(mut command: tokio::process::Command) -> std::process::Output {
    tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .expect("iii call ended")
        .expect("iii call ran")
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn iii_call_draws_up_build_and_down_and_prints_logs_as_text() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let tmp = tempfile::tempdir().unwrap();
    let started = tmp.path().join("workers/web/started");
    let file = project(
        tmp.path(),
        "namespace: drawn-lifecycle\nstartup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  web:\n    worker: path://./workers/web\n    scripts:\n      build: \"echo compiling web\"\n      run: \"echo hello from web && echo started >> started && sleep 30\"\n",
        &["web"],
    );
    let file_arg = format!("file={}", file.display());

    let up = iii_call(port, &["compose::up", &file_arg]).output();
    let ready = async {
        wait_for_start_markers(&[started.as_path()]).await;
        register_test_worker(port, "drawn-lifecycle", "web")
    };
    let (up, web) =
        tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(up, ready) })
            .await
            .expect("iii call compose::up ended");
    let up = up.expect("iii call ran");
    let stderr = String::from_utf8_lossy(&up.stderr);
    assert!(up.status.success(), "{stderr}");
    assert!(up.stdout.is_empty(), "{stderr}");
    assert!(
        stderr.lines().any(|line| line == "web: starting worker"),
        "{stderr}"
    );
    assert!(
        stderr
            .lines()
            .last()
            .is_some_and(|line| line.starts_with("✓ every container is ready (")),
        "{stderr}"
    );

    // One worker: its lines as they were written. Every worker: each labelled with its own.
    let logs = run(iii_call(port, &["compose::logs", &file_arg, "worker=web"])).await;
    let stdout = String::from_utf8_lossy(&logs.stdout);
    assert!(logs.status.success(), "{stdout}");
    assert!(
        stdout.lines().any(|line| line == "hello from web"),
        "{stdout}"
    );
    let logs = run(iii_call(port, &["compose::logs", &file_arg])).await;
    let stdout = String::from_utf8_lossy(&logs.stdout);
    assert!(
        stdout.lines().any(|line| line == "web │ hello from web"),
        "{stdout}"
    );

    // Followed from the end of the log (`tail=0`): only what is written after it began, until the
    // caller's Ctrl+C ends the call cleanly. Nothing tells when the follow has read the log's end,
    // so the build, which writes into web's log, runs until the follow prints a line: a build
    // written before that first read costs one more build, never a wrong answer.
    use tokio::io::AsyncBufReadExt;
    let mut follow = iii_call(
        port,
        &[
            "compose::logs",
            &file_arg,
            "worker=web",
            "tail=0",
            "follow=true",
        ],
    );
    follow
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut following = follow.spawn().expect("iii call ran");
    let mut followed = tokio::io::BufReader::new(following.stdout.take().unwrap()).lines();
    let (first, build) = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let build = run(iii_call(port, &["compose::build", &file_arg, "worker=web"])).await;
            assert!(
                build.status.success(),
                "{}",
                String::from_utf8_lossy(&build.stderr)
            );
            // `next_line` is cancel safe: a line being read when the wait ends is kept.
            let waited = Duration::from_secs(2);
            if let Ok(line) = tokio::time::timeout(waited, followed.next_line()).await {
                break (line.unwrap(), build);
            }
        }
    })
    .await
    .expect("the follow printed what was written after it began");
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert_eq!(
        first.as_deref(),
        Some("[build] compiling web"),
        "only lines written after the follow began"
    );
    let pid = following.id().expect("still running").to_string();
    // One SIGINT, as one Ctrl+C sends: the classification of a repeated signal is covered by
    // `on_signal`'s own tests, with times a subprocess cannot promise.
    std::process::Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .expect("kill ran");
    let status = tokio::time::timeout(Duration::from_secs(15), following.wait())
        .await
        .expect("a Ctrl+C ends a followed read")
        .expect("iii call ended");
    assert!(status.success(), "{status:?}");

    let lines: Vec<&str> = stderr.lines().collect();
    let printed = lines.iter().position(|line| *line == "web │ compiling web");
    let finished = lines
        .iter()
        .position(|line| line.starts_with("web: scripts.build finished ("));
    assert!(
        printed
            .zip(finished)
            .is_some_and(|(printed, finished)| printed < finished),
        "the build's own lines are printed before its row ends: {stderr}"
    );
    assert!(
        stderr
            .lines()
            .last()
            .is_some_and(|line| line.starts_with("✓ every requested build finished (")),
        "{stderr}"
    );

    let down = run(iii_call(port, &["compose::down", &file_arg])).await;
    let stderr = String::from_utf8_lossy(&down.stderr);
    assert!(down.status.success(), "{stderr}");
    assert!(
        stderr.lines().any(|line| line == "web: stopping"),
        "{stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("web: stopped (")),
        "{stderr}"
    );
    assert!(
        stderr
            .lines()
            .last()
            .is_some_and(|line| line.starts_with("✓ every container stopped (")),
        "{stderr}"
    );

    web.shutdown_async().await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn add_starts_a_managed_project_declared_with_null_containers() {
    isolate_state();
    let port = spawn_engine().await;

    let tmp = tempfile::tempdir().unwrap();
    let worker_dir = tmp.path().join("workers/state");
    std::fs::create_dir_all(&worker_dir).expect("worker dir");
    std::fs::write(
        worker_dir.join("iii.worker.yaml"),
        "scripts:\n  start: \"echo started > started && sleep 30\"\n",
    )
    .expect("write worker manifest");

    let file = tmp.path().join("worker-compose.yaml");
    std::fs::write(
        &file,
        format!(
            "namespace: empty-add\nstartup_timeout: 3s\nstop_timeout: 100ms\nengine:\n  url: ws://127.0.0.1:{port}\n  workers: {{}}\ncontainers:\n"
        ),
    )
    .expect("write compose file");
    let compose = ComposeFile::load(&file).expect("empty managed project should parse");
    let engine = compose.engine.clone().expect("managed engine spec");

    let daemon_namespace = "empty-add-daemon";
    let daemon = Daemon::start(
        format!("ws://127.0.0.1:{port}"),
        daemon_namespace.to_string(),
        None,
        EnginePolicy::Managed {
            owner: compose.path.clone(),
            spec: engine,
        },
    );
    remote::register(&daemon);
    tokio::time::sleep(Duration::from_millis(600)).await;

    let up = call_in(
        port,
        Some(daemon_namespace),
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("empty managed project should start");
    assert_eq!(up["status"], "ok", "{up}");
    assert_eq!(up["changed"], false, "{up}");
    assert!(
        up.get("containers").is_none(),
        "mutation leaked internals: {up}"
    );

    let started = worker_dir.join("started");
    let add = call_in(
        port,
        Some(daemon_namespace),
        "compose::add",
        json!({
            "file": file.to_str().unwrap(),
            "workers": ["./workers/state"],
        }),
    );
    let ready = async {
        wait_for_start_markers(&[started.as_path()]).await;
        let worker = register_test_worker(port, "empty-add", "state");
        worker.register_function(
            "state::ping",
            RegisterFunction::new_async(|input: Value| async move {
                Ok(json!({ "pong": input["message"] }))
            }),
        );
        wait_for_worker_state(&daemon, "empty-add", "state", true).await;
        worker
    };
    let (result, worker) = tokio::join!(add, ready);
    let result = result.expect("compose::add should answer");

    assert_eq!(result["status"], "accepted", "{result}");
    assert_eq!(result["requested"], 1, "{result}");
    let operation_id = result["operation_id"]
        .as_str()
        .expect("accepted add should name its operation");
    assert!(
        result.get("up").is_none(),
        "mutation leaked internals: {result}"
    );
    let operation = wait_for_operation(port, Some(daemon_namespace), operation_id).await;
    assert_eq!(operation["status"], "succeeded", "{operation}");

    let edited = std::fs::read_to_string(&file).expect("read edited compose file");
    assert!(
        edited.contains("containers:\n  # added by compose::add\n  state:\n"),
        "first worker was not written as a block: {edited}"
    );

    let ping = call_in(
        port,
        Some("empty-add"),
        "state::ping",
        json!({ "message": "hello" }),
    )
    .await
    .expect("the added worker function should answer");
    assert_eq!(ping, json!({ "pong": "hello" }));

    let stop = call_in(
        port,
        Some(daemon_namespace),
        "compose::stop",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("managed project should stop");
    // Projects are named by their canonical path, the registry key: on macOS
    // the tempdir is reached through the /var -> /private/var symlink.
    assert_eq!(
        stop["stopping"],
        json!([file.canonicalize().unwrap()]),
        "{stop}"
    );

    worker.shutdown_async().await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn update_accepts_multiple_workers_and_publishes_one_terminal_operation() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let file = project(
        tmp.path(),
        r#"
namespace: update
containers:
  state:
    worker: package://api.workers.iii.dev/state
    version: "1.2.3"
  cache:
    worker: package://api.workers.iii.dev/cache
    version: "2.3.4"
"#,
        &[],
    );
    let operation_id = format!("compose:update-test:00000000-0000-0000-0000-{}", port);
    let result = call(
        port,
        "compose::update",
        json!({
            "file": file.to_str().unwrap(),
            "workers": ["state@1.2.3", "cache@2.3.4"],
            "operation_id": operation_id,
        }),
    )
    .await
    .expect("compose::update should answer");

    assert_eq!(result["status"], "accepted", "{result}");
    assert_eq!(result["requested"], 2, "{result}");
    assert_eq!(result["operation_id"], operation_id, "{result}");
    let operation = wait_for_operation(port, None, &operation_id).await;
    assert_eq!(operation["status"], "succeeded", "{operation}");
    assert_eq!(operation["requested"], 2, "{operation}");

    daemon.shutdown().await;
}

/// A client follows an operation by observing `compose::on-operation-progress`
/// with filters on the operation id and on terminal events.
#[tokio::test(flavor = "multi_thread")]
async fn an_observer_filtered_on_one_operation_receives_its_terminal_progress() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let follower = register_worker(
        &format!("ws://127.0.0.1:{port}"),
        InitOptions {
            metadata: Some(iii_sdk::iii::WorkerMetadata {
                name: format!("progress-follower-{}", uuid::Uuid::new_v4()),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel::<Value>();
    follower.register_function(
        "test::operation-progress",
        RegisterFunction::new(move |payload: Value| {
            let _ = events_tx.send(payload["input"].clone());
            Ok::<_, iii_sdk::Error>(Value::Null)
        }),
    );
    let operation_id = format!("compose:progress-test:00000000-0000-0000-0000-{port}");
    let observer = follower.observe(
        Source::function(iii_compose::operation::PROGRESS_FUNCTION_ID)
            .filters(json!({
                "input.operation_id": { "$eq": operation_id },
                "input.terminal": { "$eq": true },
            }))
            .capture([Capture::Input]),
        "test::operation-progress",
    );
    tokio::time::timeout(Duration::from_secs(5), observer.ready())
        .await
        .expect("observer should become active in time")
        .expect("compose::on-operation-progress should be observable");

    let tmp = tempfile::tempdir().unwrap();
    let file = project(
        tmp.path(),
        r#"
namespace: progress
containers:
  state:
    worker: package://api.workers.iii.dev/state
    version: "1.2.3"
"#,
        &[],
    );
    let result = call(
        port,
        "compose::update",
        json!({
            "file": file.to_str().unwrap(),
            "workers": ["state@1.2.3"],
            "operation_id": operation_id,
        }),
    )
    .await
    .expect("compose::update should answer");
    assert_eq!(result["status"], "accepted", "{result}");

    let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
        .await
        .expect("the terminal progress event should be delivered")
        .expect("progress channel open");
    assert_eq!(event["operation_id"], operation_id, "{event}");
    assert_eq!(event["terminal"], true, "{event}");
    assert_eq!(event["phase"], "complete", "{event}");
    let operation = wait_for_operation(port, None, &operation_id).await;
    assert_eq!(operation["last_sequence"], event["sequence"], "{operation}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        events.try_recv().is_err(),
        "the filters deliver only this operation's terminal event"
    );

    observer.dispose().await.expect("dispose observer");
    follower.shutdown_async().await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_accepts_multiple_workers_and_keeps_survivors_running() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let foundation_started = tmp.path().join("workers/foundation/started");
    let keep_started = tmp.path().join("workers/keep/started");
    let discard_started = tmp.path().join("workers/discard/started");
    let file = project(
        tmp.path(),
        r#"
namespace: removal
startup_timeout: 3s
stop_timeout: 100ms
containers:
  foundation:
    worker: path://./workers/foundation
    scripts:
      run: "touch started && sleep 30"
  keep:
    worker: path://./workers/keep
    start_after: [foundation]
    scripts:
      run: "touch started && sleep 30"
  discard:
    worker: path://./workers/discard
    scripts:
      run: "touch started && sleep 30"
"#,
        &["foundation", "keep", "discard"],
    );

    // Each child creates its marker only after compose has captured the
    // readiness baseline and spawned it. Registration therefore cannot race
    // with baseline capture.
    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    );
    let ready = async {
        wait_for_start_markers(&[foundation_started.as_path(), discard_started.as_path()]).await;
        let foundation = register_test_worker(port, "removal", "foundation");
        let discard = register_test_worker(port, "removal", "discard");
        wait_for_worker_state(&daemon, "removal", "foundation", true).await;
        wait_for_worker_state(&daemon, "removal", "discard", true).await;
        wait_for_start_markers(&[keep_started.as_path()]).await;
        let keep = register_test_worker(port, "removal", "keep");
        wait_for_worker_state(&daemon, "removal", "keep", true).await;
        (foundation, keep, discard)
    };
    let (up, (foundation, keep, discard)) = tokio::join!(up, ready);
    let up = up.expect("compose::up should answer");
    assert_eq!(up["status"], "ok", "project did not start: {up}");

    let before = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("status before remove");
    assert_eq!(
        operation_containers(&before),
        vec!["discard", "foundation", "keep"],
        "initial up used the wrong worker set: {before}"
    );
    let pid = |status: &Value, key: &str| {
        status["containers"]
            .as_array()
            .expect("containers")
            .iter()
            .find(|container| container["container"] == key)
            .unwrap_or_else(|| panic!("missing {key}: {status}"))["pid"]
            .as_u64()
            .unwrap_or_else(|| panic!("missing pid for {key}: {status}"))
    };
    let keep_pid = pid(&before, "keep");
    let operation_id = format!("compose:remove-test:00000000-0000-0000-0000-{}", port);
    let result = call(
        port,
        "compose::remove",
        json!({
            "file": file.to_str().unwrap(),
            "workers": ["foundation", "discard"],
            "operation_id": operation_id,
        }),
    )
    .await
    .expect("compose::remove should answer");

    assert_eq!(result["status"], "accepted", "{result}");
    assert_eq!(result["requested"], 2, "{result}");
    assert_eq!(result["operation_id"], operation_id, "{result}");
    for internal in ["containers", "down", "restarted", "up", "changed", "worker"] {
        assert!(
            result.get(internal).is_none(),
            "mutation leaked {internal}: {result}"
        );
    }
    let operation = wait_for_operation(port, None, &operation_id).await;
    assert_eq!(operation["status"], "succeeded", "{operation}");

    let edited = std::fs::read_to_string(&file).expect("read edited compose file");
    assert!(
        edited.contains("  keep:"),
        "kept worker was removed: {edited}"
    );
    assert!(
        !edited.contains("start_after: [foundation]"),
        "dependency edge survived: {edited}"
    );
    assert!(
        !edited.contains("  foundation:"),
        "named worker survived: {edited}"
    );
    assert!(
        !edited.contains("  discard:"),
        "second named worker survived: {edited}"
    );

    let after = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("status after remove");
    assert_eq!(
        pid(&after, "keep"),
        keep_pid,
        "dependent restarted: {after}"
    );
    assert!(
        after["containers"]
            .as_array()
            .expect("containers")
            .iter()
            .all(|container| !matches!(
                container["container"].as_str(),
                Some("foundation" | "discard")
            )),
        "removed workers remain declared: {after}"
    );

    let later_up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("up after remove should still answer");
    assert_eq!(later_up["status"], "ok", "{later_up}");
    assert_eq!(
        later_up["changed"], false,
        "later up moved workers: {later_up}"
    );

    let final_status = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("final status");
    assert_eq!(pid(&final_status, "keep"), keep_pid);

    foundation.shutdown_async().await;
    keep.shutdown_async().await;
    discard.shutdown_async().await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_file_is_one_project_however_it_is_spelled() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let orders = project(tmp.path(), TWO_WORKERS, &["database", "api"]);
    // The same file by a longer route. Treating this as a second project would
    // put two supervisors on one set of containers.
    let roundabout = tmp.path().join(".").join("worker-compose.yaml");

    for spelling in [&orders, &roundabout] {
        call(
            port,
            "compose::status",
            json!({ "file": spelling.to_str().unwrap() }),
        )
        .await
        .unwrap_or_else(|err| panic!("status should load {spelling:?}: {err}"));
    }

    let listed = call(port, "compose::list", json!({}))
        .await
        .expect("compose::list should answer");
    assert_eq!(
        listed["projects"].as_array().expect("projects").len(),
        1,
        "one file is one project: {listed}"
    );

    daemon.shutdown().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_cancels_remote_up_pre_run_and_reaps_its_process() {
    assert_shutdown_during_start(false, true).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_cancels_remote_up_readiness_and_reaps_its_process() {
    assert_shutdown_during_start(false, false).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_cancels_restart_pre_run_and_reaps_its_process() {
    assert_shutdown_during_start(true, true).await;
}

#[cfg(unix)]
async fn assert_shutdown_during_start(restart: bool, hook: bool) {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("pending.sh"),
        "echo $$ > pending.tmp; mv pending.tmp pending.pid; exec sleep 60\n",
    )
    .unwrap();
    let script = "exec sh pending.sh";
    let scripts = if hook {
        json!({ "pre_run": script, "pre_run_timeout": "60s", "run": "echo unexpected > ran" })
    } else {
        json!({ "run": script })
    };
    let file = project(
        tmp.path(),
        &serde_yaml::to_string(&json!({
            "namespace": "cancel-start", "startup_timeout": "60s", "stop_timeout": "100ms",
            "containers": { "worker": { "worker": "path://.", "scripts": scripts } }
        }))
        .unwrap(),
        &[],
    );
    let project = daemon.project(&file).await.unwrap();
    let pending = tokio::spawn(async move {
        if restart {
            project.restart_one("worker", "cancel-restart".into()).await
        } else {
            project.up(None, "cancel-up".into()).await
        }
    });
    let marker = tmp.path().join("pending.pid");
    wait_for_start_markers(&[&marker]).await;
    let pid: u32 = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(5), daemon.shutdown()).await;
    // Failure cleanup must not leave a test fixture alive on a regression.
    if stopped.is_err() {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
        pending.abort();
        daemon.shutdown().await;
    }
    stopped.expect("shutdown must not wait for the 60-second startup timeout");
    let result = pending.await.unwrap();
    assert_eq!(result.status, iii_compose::lifecycle::OpStatus::Failed);
    assert!(
        !iii_compose::process::is_running(pid),
        "pending process survived shutdown"
    );
    assert!(
        !tmp.path().join("ran").exists(),
        "run started after the hook was cancelled"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_interrupts_a_supervised_replacement_waiting_for_readiness() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("worker.sh"),
        "echo $$ >> pids; while [ ! -f die ]; do sleep 0.05; done; rm -f die; exit 1\n",
    )
    .unwrap();
    let file = project(
        tmp.path(),
        &serde_yaml::to_string(&json!({
            "namespace": "cancel-supervisor", "startup_timeout": "60s", "stop_timeout": "100ms",
            "containers": { "worker": { "worker": "path://.", "restart": "on-failure",
                "scripts": { "run": "exec sh worker.sh" }
            } }
        }))
        .unwrap(),
        &[],
    );
    let pids = tmp.path().join("pids");
    let ready = async {
        wait_for_attempts(&pids, 1).await;
        let worker = register_test_worker(port, "cancel-supervisor", "worker");
        wait_for_worker_state(&daemon, "cancel-supervisor", "worker", true).await;
        worker
    };
    let (up, worker) = tokio::join!(daemon.up(Some(&file), None, "initial".into()), ready);
    assert_eq!(up.unwrap().status, iii_compose::lifecycle::OpStatus::Ok);
    worker.shutdown_async().await;
    wait_for_worker_state(&daemon, "cancel-supervisor", "worker", false).await;
    std::fs::write(tmp.path().join("die"), "").unwrap();
    wait_for_attempts(&pids, 2).await;
    let pid: u32 = std::fs::read_to_string(&pids)
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .parse()
        .unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(5), daemon.shutdown()).await;
    if stopped.is_err() {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(-(pid as i32)),
            nix::sys::signal::Signal::SIGKILL,
        );
        daemon.shutdown().await;
    }
    stopped.expect("the supervisor must release its lock when daemon shutdown is requested");
    assert!(!iii_compose::process::is_running(pid));
    assert_eq!(std::fs::read_to_string(&pids).unwrap().lines().count(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_that_never_registers_times_out_and_rolls_back() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    // `sleep` is a process, not a worker: it never registers, so readiness can
    // never be satisfied. This is the failure the rollback exists for.
    let tmp = tempfile::tempdir().unwrap();
    let file = project(tmp.path(), TWO_WORKERS, &["database", "api"]);

    let result = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("compose::up answers even when it fails");

    assert_eq!(result["status"], "failed");
    assert_eq!(result["error"]["code"], "STARTUP_TIMEOUT");
    assert!(
        result.get("containers").is_none(),
        "mutation leaked internals: {result}"
    );

    // Nothing was left running: the timed-out child was stopped, and `api`
    // never started because its dependency failed.
    let status = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("status after a failed up");
    for container in status["containers"].as_array().unwrap() {
        assert_ne!(
            container["state"], "ready",
            "no container may report ready after a failed up: {container}"
        );
    }

    daemon.shutdown().await;
}

/// The default `required: false` moves the blast radius of a failed start from
/// the whole operation to the one container that failed, and a dependent
/// starts on the same declaration: `start_after` is a start order, not a claim
/// that the dependent cannot run without it.
#[tokio::test(flavor = "multi_thread")]
async fn a_container_uses_the_false_required_default_and_its_dependent_still_starts() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let api_started = tmp.path().join("workers/api/started");
    let file = project(
        tmp.path(),
        r#"
namespace: optional
startup_timeout: 2s
stop_timeout: 100ms
containers:
  mailer:
    worker: path://./workers/mailer
    scripts:
      run: "sleep 30"
  api:
    worker: path://./workers/api
    start_after: [mailer]
    scripts:
      run: "touch started && sleep 30"
"#,
        &["mailer", "api"],
    );

    // `mailer` never registers, so it times out. `api` waits behind it and is
    // started anyway once that failure is recorded.
    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    );
    let ready = async {
        wait_for_start_markers(&[api_started.as_path()]).await;
        let api = register_test_worker(port, "optional", "api");
        wait_for_worker_state(&daemon, "optional", "api", true).await;
        api
    };
    let (up, api) = tokio::join!(up, ready);
    let up = up.expect("compose::up should answer");

    assert_eq!(
        up["status"], "ok",
        "a container that is not required must not fail the operation: {up}"
    );
    assert_eq!(
        up["not_required_failures"],
        json!(["mailer"]),
        "the return has to name what is down under an ok: {up}"
    );
    assert!(
        up.get("error").is_none(),
        "a successful operation must not carry a top-level error: {up}"
    );

    // Rollback is what `required: true` buys, so nothing may have been undone.
    let status = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("status after a contained failure");
    let container = |key: &str| {
        status["containers"]
            .as_array()
            .expect("containers")
            .iter()
            .find(|container| container["container"] == key)
            .unwrap_or_else(|| panic!("missing {key}: {status}"))
            .clone()
    };
    assert_eq!(
        container("api")["state"],
        "ready",
        "dependent was rolled back: {status}"
    );
    // A start that never registered is a failure with a reason, not a stop.
    assert_eq!(container("mailer")["state"], "failed", "{status}");
    assert_eq!(
        container("mailer")["last_error"],
        "container 'mailer' was not ready after 2s",
        "{status}"
    );

    api.shutdown_async().await;
    daemon.shutdown().await;
}

/// A restart policy also covers the first start. This worker rejects two
/// `pre_run` attempts and accepts the third, so `up` must keep the operation
/// open through retry 2/5 and return only after the worker is ready.
#[tokio::test(flavor = "multi_thread")]
async fn a_pre_run_failure_is_retried_before_up_settles() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let attempts = tmp.path().join("workers/api/attempts");
    let started = tmp.path().join("workers/api/started");
    let file = project(
        tmp.path(),
        r#"
namespace: startup-retry
startup_timeout: 5s
stop_timeout: 100ms
containers:
  api:
    worker: path://./workers/api
    required: true
    restart: on-failure
    scripts:
      pre_run: "printf 'attempt\\n' >> attempts; [ $(wc -l < attempts) -ge 3 ]"
      run: "touch started && sleep 30"
"#,
        &["api"],
    );

    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    );
    let ready = async {
        wait_for_attempts(&attempts, 3).await;
        wait_for_start_markers(&[started.as_path()]).await;
        let api = register_test_worker(port, "startup-retry", "api");
        wait_for_worker_state(&daemon, "startup-retry", "api", true).await;
        api
    };
    let (up, api) = tokio::join!(up, ready);
    let up = up.expect("compose::up should answer");

    assert_eq!(up["status"], "ok", "the retried worker did not start: {up}");
    assert_eq!(
        std::fs::read_to_string(&attempts)
            .expect("read attempts")
            .lines()
            .count(),
        3,
        "the original start and two replacements should run"
    );

    api.shutdown_async().await;
    daemon.shutdown().await;
}

/// A ready container that exits comes back instead of taking its dependents
/// down with it when it declares `restart: on-failure`.
///
/// The dependent staying up is the point. A restart is one container bouncing,
/// so `web` sees its dependency drop and reconnect, which is the cost the file
/// asked for by declaring the policy at all.
#[tokio::test(flavor = "multi_thread")]
async fn a_ready_container_that_exits_is_restarted_and_its_dependent_stays_up() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let attempts = tmp.path().join("workers/api/attempts");
    let die = tmp.path().join("workers/api/die");
    let web_started = tmp.path().join("workers/web/started");

    // `api` records every incarnation, then exits non-zero the moment `die`
    // appears. It removes the file on its way out so the replacement survives
    // and the test controls exactly how many times it crashes.
    let file = project(
        tmp.path(),
        r#"
namespace: restarts
startup_timeout: 5s
stop_timeout: 100ms
containers:
  api:
    worker: path://./workers/api
    restart: on-failure
    scripts:
      run: "echo up >> attempts; while [ ! -f die ]; do sleep 0.05; done; rm -f die; exit 1"
  web:
    worker: path://./workers/web
    start_after: [api]
    scripts:
      run: "touch started && sleep 30"
"#,
        &["api", "web"],
    );

    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    );
    let ready = async {
        wait_for_start_markers(&[attempts.as_path()]).await;
        let api = register_test_worker(port, "restarts", "api");
        wait_for_worker_state(&daemon, "restarts", "api", true).await;
        wait_for_start_markers(&[web_started.as_path()]).await;
        let web = register_test_worker(port, "restarts", "web");
        wait_for_worker_state(&daemon, "restarts", "web", true).await;
        (api, web)
    };
    let (up, (api, web)) = tokio::join!(up, ready);
    let up = up.expect("compose::up should answer");
    assert_eq!(up["status"], "ok", "the project should start: {up}");

    // Kill the ready container. A real worker's registration dies with its
    // process; here the test holds that identity, so it has to let go for the
    // replacement to be able to take the name.
    std::fs::write(&die, "").expect("ask api to exit");
    api.shutdown_async().await;
    wait_for_worker_state(&daemon, "restarts", "api", false).await;

    // The supervisor spawns a replacement, which reaches the same barrier.
    wait_for_attempts(&attempts, 2).await;
    let api = register_test_worker(port, "restarts", "api");
    wait_for_container_state(port, &file, "api", "ready").await;

    let status = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("status after a supervised restart");
    let state = |key: &str| {
        status["containers"]
            .as_array()
            .expect("containers")
            .iter()
            .find(|container| container["container"] == key)
            .unwrap_or_else(|| panic!("missing {key}: {status}"))["state"]
            .clone()
    };
    assert_eq!(
        state("api"),
        "ready",
        "the restarted container should be ready again: {status}"
    );
    assert_eq!(
        state("web"),
        "ready",
        "a restart must not cascade to dependents: {status}"
    );

    api.shutdown_async().await;
    web.shutdown_async().await;
    daemon.shutdown().await;
}

/// A project of one `start-first` worker, up, with its process registered by the test: `starts`
/// has one line with the process's pid per start, and the second start does `second`.
async fn start_first_project(
    port: u16,
    daemon: &Daemon,
    dir: &std::path::Path,
    namespace: &str,
    second: &str,
) -> (std::path::PathBuf, std::path::PathBuf, iii_sdk::IIIClient) {
    let file = project(
        dir,
        &format!(
            r#"
namespace: {namespace}
startup_timeout: 5s
stop_timeout: 5s
containers:
  api:
    worker: path://./workers/api
    config_override:
      mode: declared
    restart:
      condition: on-failure
      order: start-first
    scripts:
      run: "sh ./run.sh"
"#
        ),
        &["api"],
    );
    std::fs::write(
        dir.join("workers/api/run.sh"),
        format!(
            "echo \"$III_ISOLATION\" >> isolation\necho $$ >> starts\nif [ $(wc -l < starts) -eq 2 ]; then {second}; fi\nexec sleep 30\n"
        ),
    )
    .unwrap();
    let starts = dir.join("workers/api/starts");
    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    );
    let ready = async {
        wait_for_attempts(&starts, 1).await;
        let api = register_answering_worker(port, namespace, "old");
        wait_for_worker_state(daemon, namespace, "api", true).await;
        api
    };
    let (up, api) = tokio::join!(up, ready);
    let up = up.expect("compose::up should answer");
    assert_eq!(up["status"], "ok", "{up}");
    (file, starts, api)
}

/// The `III_ISOLATION` the latest start recorded in `dir` got: what a worker declares, which the
/// test declares for it.
fn isolation(dir: &std::path::Path) -> Option<String> {
    let recorded = std::fs::read_to_string(dir.join("isolation")).unwrap_or_default();
    let latest = recorded.lines().last()?.trim();
    (!latest.is_empty()).then(|| latest.to_string())
}

/// [`register_test_worker`], as the replacement its process says it is.
fn register_replacement(
    port: u16,
    namespace: &str,
    name: &str,
    dir: &std::path::Path,
) -> iii_sdk::IIIClient {
    let metadata = iii_sdk::iii::WorkerMetadata {
        name: name.to_string(),
        namespace: Some(namespace.to_string()),
        isolation: isolation(dir),
        ..Default::default()
    };
    register_worker(
        &format!("ws://127.0.0.1:{port}"),
        InitOptions {
            metadata: Some(metadata),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        },
    )
}

/// Worker `api`, whose `api::who` answers `who` after the payload's `ms`.
fn register_answering_worker(port: u16, namespace: &str, who: &'static str) -> iii_sdk::IIIClient {
    answering(register_test_worker(port, namespace, "api"), who)
}

fn answering(api: iii_sdk::IIIClient, who: &'static str) -> iii_sdk::IIIClient {
    api.register_function(
        "api::who",
        RegisterFunction::new_async(move |input: Value| async move {
            let ms = input["ms"].as_u64().unwrap_or_default();
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok::<_, iii_sdk::Error>(json!(who))
        }),
    );
    api
}

fn pids(starts: &std::path::Path) -> Vec<i32> {
    std::fs::read_to_string(starts)
        .unwrap()
        .lines()
        .map(|line| line.trim().parse().unwrap())
        .collect()
}

/// Whether it runs. One that has ended, and waits for a PID 1 that collects it late, does not.
fn alive(pid: i32) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    if let Some((_, after_name)) = stat.rsplit_once(')')
        && after_name.trim_start().starts_with('Z')
    {
        return false;
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// `order: start-first`: the running worker serves until the new one has registered, finishes the
/// call it is running, and only then is stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_first_restart_replaces_the_worker_without_a_gap() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let tmp = tempfile::tempdir().unwrap();
    let (file, starts, old) =
        start_first_project(port, &daemon, tmp.path(), "start-first", "true").await;
    let who = |ms: u64| call_in(port, Some("start-first"), "api::who", json!({ "ms": ms }));
    // A call that says it arrived, and is answered when the test lets it.
    let (arrived, answer) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let held = |api: &iii_sdk::IIIClient, who: &'static str| {
        let (arrived, answer) = (arrived.clone(), answer.clone());
        api.register_function(
            "api::held",
            RegisterFunction::new_async(move |_: Value| {
                let (arrived, answer) = (arrived.clone(), answer.clone());
                async move {
                    arrived.notify_one();
                    answer.notified().await;
                    Ok::<_, iii_sdk::Error>(json!(who))
                }
            }),
        );
    };
    held(&old, "old");

    let restart = call(
        port,
        "compose::restart",
        json!({ "file": file.to_str().unwrap(), "worker": "api" }),
    );
    let replaced = async {
        wait_for_attempts(&starts, 2).await;
        assert!(
            alive(pids(&starts)[0]),
            "the running process is not stopped first"
        );
        assert_eq!(who(0).await.unwrap(), "old");
        let long = tokio::spawn(call_in(port, Some("start-first"), "api::held", json!({})));
        tokio::time::timeout(Duration::from_secs(10), arrived.notified())
            .await
            .expect("the running worker gets the call");
        let api = tmp.path().join("workers/api");
        let new = answering(
            register_replacement(port, "start-first", "api", &api),
            "new",
        );
        held(&new, "new");
        // Every call from here on is answered, first by one and then by the other.
        let by_the_new =
            async { while who(0).await.expect("a call through the replacement") != "new" {} };
        tokio::time::timeout(Duration::from_secs(20), by_the_new)
            .await
            .expect("the replacement takes over");
        assert!(
            alive(pids(&starts)[0]),
            "the replaced process stays until its call is answered"
        );
        answer.notify_one();
        assert_eq!(long.await.unwrap().unwrap(), "old");
        new
    };
    let (restart, new) = tokio::join!(restart, replaced);
    let restart = restart.expect("compose::restart should answer");
    assert_eq!(restart["status"], "ok", "{restart}");
    let pids = pids(&starts);
    assert_eq!(pids.len(), 2);
    assert!(!alive(pids[0]), "the replaced process is stopped");
    assert!(alive(pids[1]));
    old.shutdown_async().await;
    assert_eq!(who(0).await.unwrap(), "new");

    new.shutdown_async().await;
    daemon.shutdown().await;
}

/// A replacement that does not start is reported, and the running worker keeps serving.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_first_restart_that_fails_leaves_the_worker_running() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let tmp = tempfile::tempdir().unwrap();
    let (file, starts, old) =
        start_first_project(port, &daemon, tmp.path(), "start-first-fails", "exit 3").await;

    // Changed since it started: the restart sets the file's value again, for the new process.
    let name = "start-first-fails-api";
    for (function, more) in [
        (
            "configuration::register",
            json!({ "name": "api", "description": "", "schema": {} }),
        ),
        (
            "configuration::set",
            json!({ "value": { "mode": "changed live" } }),
        ),
    ] {
        let mut input = more;
        input["id"] = json!(name);
        call(port, function, input)
            .await
            .expect("change api's configuration");
    }

    let restart = call(
        port,
        "compose::restart",
        json!({ "file": file.to_str().unwrap(), "worker": "api" }),
    )
    .await
    .expect("compose::restart should answer");

    assert_eq!(restart["status"], "failed", "{restart}");
    assert_eq!(restart["changed"], false, "{restart}");
    assert_eq!(
        restart["error"]["code"], "CHILD_EXITED_BEFORE_REGISTRATION",
        "{restart}"
    );
    let message = restart["error"]["message"].as_str().unwrap();
    assert!(
        message.ends_with("api keeps running as it was"),
        "{message}"
    );
    let active = call(
        port,
        "configuration::get",
        json!({ "id": name, "raw": true }),
    )
    .await
    .unwrap();
    assert_eq!(
        active["value"],
        json!({ "mode": "changed live" }),
        "{active}"
    );
    assert!(alive(pids(&starts)[0]));
    wait_for_container_state(port, &file, "api", "ready").await;
    let who = call_in(port, Some("start-first-fails"), "api::who", json!({})).await;
    assert_eq!(who.unwrap(), "old");

    old.shutdown_async().await;
    daemon.shutdown().await;
}

/// One edit of two `start-first` workers, where the second one's new process fails: each is
/// replaced in turn, the first one runs with its new settings, and the second one keeps serving
/// until the same edit is asked for again.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_of_two_start_first_workers_replaces_each_in_turn() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;
    let tmp = tempfile::tempdir().unwrap();
    let container = |name: &str, more: &str| {
        format!(
            r#"  {name}:
    worker: path://./workers/{name}
{more}    restart:
      condition: on-failure
      order: start-first
    scripts:
      run: "sh ./run.sh"
"#
        )
    };
    let file = project(
        tmp.path(),
        &format!(
            "namespace: two-edited\nstartup_timeout: 5s\nstop_timeout: 5s\ncontainers:\n{}{}",
            container("api", ""),
            container("web", "    start_after: [api]\n"),
        ),
        &["api", "web"],
    );
    let run = |second: &str| {
        format!(
            "echo \"$III_ISOLATION\" >> isolation\necho $$ >> starts\necho \"$MODE\" >> modes\nif [ $(wc -l < starts) -eq 2 ]; then {second}; fi\nexec sleep 30\n"
        )
    };
    let dir = |name: &str| tmp.path().join("workers").join(name);
    std::fs::write(dir("api").join("run.sh"), run("true")).unwrap();
    std::fs::write(dir("web").join("run.sh"), run("exit 3")).unwrap();
    let (api_starts, web_starts) = (dir("api").join("starts"), dir("web").join("starts"));

    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    );
    let ready = async {
        wait_for_attempts(&api_starts, 1).await;
        let api = register_answering_worker(port, "two-edited", "old");
        wait_for_attempts(&web_starts, 1).await;
        let web = register_test_worker(port, "two-edited", "web");
        wait_for_worker_state(&daemon, "two-edited", "web", true).await;
        (api, web)
    };
    let (up, (old, web)) = tokio::join!(up, ready);
    assert_eq!(up.expect("compose::up should answer")["status"], "ok");

    let edit = json!({
        "file": file.to_str().unwrap(),
        "workers": [
            { "worker": "./workers/api", "environment": { "MODE": "new" } },
            { "worker": "./workers/web", "environment": { "MODE": "new" } },
        ],
    });
    let edited = call(port, "compose::add", edit.clone())
        .await
        .expect("compose::add should answer");
    wait_for_attempts(&api_starts, 2).await;
    assert!(alive(pids(&api_starts)[0]), "not stopped first");
    let new = answering(
        register_replacement(port, "two-edited", "api", &dir("api")),
        "new",
    );
    let operation = wait_for_operation(port, None, edited["operation_id"].as_str().unwrap()).await;
    assert_eq!(operation["status"], "failed", "{operation}");

    let who = call_in(port, Some("two-edited"), "api::who", json!({})).await;
    assert_eq!(who.unwrap(), "new");
    let (api_pids, web_pids) = (pids(&api_starts), pids(&web_starts));
    assert_eq!((api_pids.len(), web_pids.len()), (2, 2));
    assert!(!alive(api_pids[0]) && alive(api_pids[1]));
    assert!(alive(web_pids[0]), "the one that failed was not replaced");
    let modes = std::fs::read_to_string(dir("api").join("modes")).unwrap();
    assert_eq!(modes, "\nnew\n");

    // The same edit again changes nothing in the file, and web does not run what the file says.
    let retried = call(port, "compose::add", edit)
        .await
        .expect("compose::add should answer");
    wait_for_attempts(&web_starts, 3).await;
    let replaced = register_replacement(port, "two-edited", "web", &dir("web"));
    let operation = wait_for_operation(port, None, retried["operation_id"].as_str().unwrap()).await;
    assert_eq!(operation["status"], "succeeded", "{operation}");
    let (api_after, web_after) = (pids(&api_starts), pids(&web_starts));
    assert_eq!(api_after, api_pids, "api already runs it");
    assert!(!alive(web_after[0]) && alive(web_after[2]));
    let modes = std::fs::read_to_string(dir("web").join("modes")).unwrap();
    assert_eq!(modes, "\nnew\nnew\n");

    for worker in [old, new, web, replaced] {
        worker.shutdown_async().await;
    }
    daemon.shutdown().await;
}

/// `on-failure` does not restart a successful run-time exit. The worker is
/// stopped, has no live PID, and does not retain an error from an earlier
/// state.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_exit_with_on_failure_stops_without_retrying() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let attempts = tmp.path().join("workers/api/attempts");
    let done = tmp.path().join("workers/api/done");
    let file = project(
        tmp.path(),
        r#"
namespace: clean-exit
startup_timeout: 5s
stop_timeout: 100ms
containers:
  api:
    worker: path://./workers/api
    restart: on-failure
    scripts:
      run: "echo up >> attempts; while [ ! -f done ]; do sleep 0.05; done; exit 0"
"#,
        &["api"],
    );

    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    );
    let ready = async {
        wait_for_start_markers(&[attempts.as_path()]).await;
        let api = register_test_worker(port, "clean-exit", "api");
        wait_for_worker_state(&daemon, "clean-exit", "api", true).await;
        api
    };
    let (up, api) = tokio::join!(up, ready);
    assert_eq!(
        up.expect("compose::up should answer")["status"],
        "ok",
        "the project should start before the clean exit"
    );

    std::fs::write(&done, "").expect("ask api to exit cleanly");
    api.shutdown_async().await;
    wait_for_container_state(port, &file, "api", "stopped").await;

    let status = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("status after a clean exit");
    let api = status["containers"]
        .as_array()
        .expect("containers")
        .iter()
        .find(|container| container["container"] == "api")
        .unwrap_or_else(|| panic!("missing api: {status}"));
    assert_eq!(
        api["state"], "stopped",
        "clean exit was reported as failed: {status}"
    );
    assert!(
        api.get("pid").is_none(),
        "stopped worker retained a PID: {status}"
    );
    assert!(
        api.get("last_error").is_none(),
        "clean exit retained an error: {status}"
    );
    assert_eq!(
        std::fs::read_to_string(&attempts)
            .expect("read attempts")
            .lines()
            .count(),
        1,
        "on-failure restarted a successful exit"
    );

    daemon.shutdown().await;
}

/// `required` controls startup only, so a non-required container still spends
/// its restart budget after it had become ready. Once the budget is spent the
/// supervisor does what it would have done with no policy at all: fails the
/// container and takes its dependents down.
#[tokio::test(flavor = "multi_thread")]
async fn a_not_required_container_that_never_stays_up_exhausts_attempts_and_cascades() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let attempts = tmp.path().join("workers/api/attempts");
    let die = tmp.path().join("workers/api/die");
    let web_started = tmp.path().join("workers/web/started");

    // Unlike the test above, `api` leaves `die` in place, so every replacement
    // exits the moment it starts and none of them ever becomes ready.
    let file = project(
        tmp.path(),
        r#"
namespace: exhausted
startup_timeout: 2s
stop_timeout: 100ms
containers:
  api:
    worker: path://./workers/api
    required: false
    restart: on-failure
    scripts:
      run: "echo up >> attempts; while [ ! -f die ]; do sleep 0.05; done; exit 1"
  web:
    worker: path://./workers/web
    start_after: [api]
    scripts:
      run: "touch started && sleep 30"
"#,
        &["api", "web"],
    );

    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    );
    let ready = async {
        wait_for_start_markers(&[attempts.as_path()]).await;
        let api = register_test_worker(port, "exhausted", "api");
        wait_for_worker_state(&daemon, "exhausted", "api", true).await;
        wait_for_start_markers(&[web_started.as_path()]).await;
        let web = register_test_worker(port, "exhausted", "web");
        wait_for_worker_state(&daemon, "exhausted", "web", true).await;
        (api, web)
    };
    let (up, (api, web)) = tokio::join!(up, ready);
    assert_eq!(
        up.expect("compose::up should answer")["status"],
        "ok",
        "the project should start before anything crashes"
    );

    std::fs::write(&die, "").expect("ask api to exit");
    api.shutdown_async().await;

    // The old process has exited while the supervisor waits for its next
    // attempt, so status must not expose that process's PID.
    wait_for_container_state(port, &file, "api", "restarting").await;
    let restarting = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("status during retry backoff");
    let restarting_api = restarting["containers"]
        .as_array()
        .expect("containers")
        .iter()
        .find(|container| container["container"] == "api")
        .unwrap_or_else(|| panic!("missing api: {restarting}"));
    assert_eq!(restarting_api["state"], "restarting", "{restarting}");
    assert!(
        restarting_api.get("pid").is_none(),
        "a restarting worker exposed its dead PID: {restarting}"
    );

    // Every attempt is spent, and only then does the failure cascade.
    wait_for_container_state(port, &file, "api", "failed").await;

    let status = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("status after the budget is spent");
    let container = |key: &str| {
        status["containers"]
            .as_array()
            .expect("containers")
            .iter()
            .find(|container| container["container"] == key)
            .unwrap_or_else(|| panic!("missing {key}: {status}"))
            .clone()
    };
    assert_ne!(
        container("web")["state"],
        "ready",
        "a container that ran out of attempts must take its dependents down: {status}"
    );
    assert!(
        container("api")["last_error"]
            .as_str()
            .is_some_and(|reason| reason.contains("restart attempts")),
        "the record should say the supervisor gave up: {status}"
    );

    let starts = std::fs::read_to_string(&attempts)
        .map(|text| text.lines().count())
        .unwrap_or(0);
    assert_eq!(
        starts, 6,
        "one original start plus a capped five attempts, not a busy loop"
    );

    web.shutdown_async().await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn restarting_a_not_required_container_reports_its_failed_start_without_failing() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let started = tmp.path().join("workers/mailer/started");
    let manifest = tmp.path().join("workers/mailer/iii.worker.yaml");
    let file = project(
        tmp.path(),
        r#"
namespace: optional-restart
startup_timeout: 2s
stop_timeout: 100ms
containers:
  mailer:
    worker: path://./workers/mailer
    required: false
"#,
        &["mailer"],
    );
    std::fs::write(
        &manifest,
        "scripts:\n  start: \"touch started && sleep 30\"\n",
    )
    .expect("write initial worker manifest");

    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    );
    let ready = async {
        wait_for_start_markers(&[started.as_path()]).await;
        let mailer = register_test_worker(port, "optional-restart", "mailer");
        wait_for_worker_state(&daemon, "optional-restart", "mailer", true).await;
        mailer
    };
    let (up, mailer) = tokio::join!(up, ready);
    let up = up.expect("compose::up should answer");
    assert_eq!(up["status"], "ok", "initial start failed: {up}");

    mailer.shutdown_async().await;
    std::fs::write(&manifest, "scripts:\n  start: \"exit 9\"\n")
        .expect("replace worker start command");

    let restart = call(
        port,
        "compose::restart",
        json!({
            "file": file.to_str().unwrap(),
            "container": "mailer",
        }),
    )
    .await
    .expect("compose::restart should answer");

    assert_eq!(
        restart["status"], "ok",
        "a failed restart of a container that is not required must not fail: {restart}"
    );
    assert_eq!(
        restart["changed"], true,
        "stopping the old worker must report a state change: {restart}"
    );
    assert_eq!(
        restart["not_required_failures"],
        json!(["mailer"]),
        "the failed restart must name the optional container: {restart}"
    );
    assert!(
        restart.get("error").is_none(),
        "a successful restart must not carry a top-level error: {restart}"
    );

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_inherited_required_failure_is_reported_after_an_explicit_optional_failure() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let file = project(
        tmp.path(),
        r#"
namespace: optional
startup_timeout: 2s
stop_timeout: 100ms
required_default: true
containers:
  mailer:
    worker: path://./workers/mailer
    required: false
    scripts:
      run: "sleep 30"
  api:
    worker: path://./workers/api
    start_after: [mailer]
    scripts:
      run: "exit 9"
"#,
        &["mailer", "api"],
    );

    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("compose::up should answer");

    assert_eq!(
        up["status"], "failed",
        "a container that is required must fail the operation: {up}"
    );
    assert_eq!(
        up["error"]["code"], "CHILD_EXITED_BEFORE_REGISTRATION",
        "the required container error must be reported: {up}"
    );
    daemon.shutdown().await;
}

fn has_log_line(entries: &[Value], stream: &str, message: &str) -> bool {
    entries
        .iter()
        .any(|entry| entry["stream"] == stream && entry["message"] == message)
}

/// Follows `compose::logs` for the `queue` container from `cursor` until every
/// `(stream, message)` in `wanted` has been returned, or 10 s pass. A long poll
/// answers on the first new line, and stdout and stderr are captured by
/// separate readers, so lines a worker writes together can arrive in
/// different responses.
async fn follow_queue_logs(
    port: u16,
    file: &std::path::Path,
    mut cursor: Value,
    wanted: &[(&str, &str)],
) -> Vec<Value> {
    let mut entries = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !wanted
        .iter()
        .all(|(stream, message)| has_log_line(&entries, stream, message))
        && tokio::time::Instant::now() < deadline
    {
        let after = call(
            port,
            "compose::logs",
            json!({
                "file": file.to_str().unwrap(),
                "container": "queue",
                "cursors": { "queue": cursor },
                "tail": 10,
                "wait_ms": 2_000,
            }),
        )
        .await
        .expect("compose::logs should continue after its cursor");
        let batch = &after["containers"][0];
        entries.extend(
            batch["entries"]
                .as_array()
                .expect("log entries")
                .iter()
                .cloned(),
        );
        cursor = batch["cursor"].clone();
    }
    entries
}

#[tokio::test(flavor = "multi_thread")]
async fn logs_continue_from_a_cursor_after_the_worker_is_ready() {
    isolate_state();
    let port = spawn_engine().await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let started = tmp.path().join("workers/queue/started");
    let emit = tmp.path().join("workers/queue/emit-after-ready");
    let file = project(
        tmp.path(),
        r#"
namespace: worker-logs
startup_timeout: 3s
stop_timeout: 100ms
containers:
  queue:
    worker: path://./workers/queue
    scripts:
      run: |
        touch started
        printf '%s\n' 'output before ready'
        while [ ! -f emit-after-ready ]; do sleep 0.02; done
        printf '%s\n' 'output after ready'
        printf '%s\n' 'error after ready' >&2
        sleep 30
"#,
        &["queue"],
    );

    let up = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    );
    let ready = async {
        wait_for_start_markers(&[started.as_path()]).await;
        let worker = register_test_worker(port, "worker-logs", "queue");
        wait_for_worker_state(&daemon, "worker-logs", "queue", true).await;
        worker
    };
    let (up, worker) = tokio::join!(up, ready);
    let up = up.expect("compose::up should answer");
    assert_eq!(up["status"], "ok", "project did not start: {up}");

    let before = call(
        port,
        "compose::logs",
        json!({
            "file": file.to_str().unwrap(),
            "container": "queue",
            "tail": 10,
            "wait_ms": 1_000,
        }),
    )
    .await
    .expect("compose::logs should return startup output");
    assert_eq!(
        before["containers"][0]["entries"][0]["message"], "output before ready",
        "startup output was not retained: {before}"
    );
    let cursor = before["containers"][0]["cursor"].clone();

    std::fs::write(&emit, "now").expect("release worker output");
    let entries = follow_queue_logs(
        port,
        &file,
        cursor,
        &[
            ("stdout", "output after ready"),
            ("stderr", "error after ready"),
        ],
    )
    .await;
    assert!(
        has_log_line(&entries, "stdout", "output after ready"),
        "stdout after readiness was not returned: {entries:?}"
    );
    assert!(
        has_log_line(&entries, "stderr", "error after ready"),
        "stderr after readiness was not returned: {entries:?}"
    );

    worker.shutdown_async().await;
    call(
        port,
        "compose::down",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("compose::down should stop the fixture");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_daemon_on_one_engine_is_refused() {
    isolate_state();
    let port = spawn_engine().await;

    let first = start_daemon(port).await;
    // Same id, so both would own `compose::up` in the same namespace and the
    // engine would route a call to one of them, leaving the other holding
    // projects nobody can address. The fixed worker name turns that into a
    // rejection: the `(id, compose)` lease is the only race-free way to say a
    // machine identity is already taken.
    let second = start_daemon(port).await;

    let mut rejected = false;
    for _ in 0..40 {
        if second.fatal_error().is_some() {
            rejected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(
        rejected,
        "the second daemon must be told it lost the name, not sit there unreachable"
    );

    // And the first is still the one answering.
    let listed = call(port, "compose::list", json!({}))
        .await
        .expect("the daemon that won still serves");
    assert_eq!(listed["daemon"], "compose");

    second.abandon().await;
    first.shutdown().await;
}

/// Two machines, one engine — the point of the id.
///
/// Distinct ids are distinct namespaces, so both daemons keep `compose::*`
/// and an operator picks one with `--namespace`. Without this, an engine holds
/// exactly one machine and compose cannot supervise anything it is not running
/// beside.
#[tokio::test]
async fn two_daemons_with_distinct_ids_both_serve() {
    isolate_state();
    let port = spawn_engine().await;

    let _a = start_daemon_named(port, "pc-a").await;
    let _b = start_daemon_named(port, "pc-b").await;

    // Neither was rejected: the lease is `(id, compose)`, and these are two.
    for (daemon, id) in [(&_a, "pc-a"), (&_b, "pc-b")] {
        assert!(
            daemon.fatal_error().is_none(),
            "{id} should have kept its registration"
        );
    }

    // And each answers on its own address, reporting its own identity — an
    // operator who names the wrong one must not silently reach the other.
    for id in ["pc-a", "pc-b"] {
        let listed = call_in(port, Some(id), "compose::list", json!({}))
            .await
            .unwrap_or_else(|err| panic!("{id} should answer in its own namespace: {err}"));
        assert_eq!(listed["daemon_namespace"], id);
    }

    // A bare call still resolves in `default`, where neither of them is, so it
    // reaches nothing rather than picking a machine for the caller.
    assert!(
        call(port, "compose::list", json!({})).await.is_err(),
        "a call with no namespace must not be routed to an arbitrary daemon"
    );
}

/// `namespace=` in the payload is a guard, not a route.
///
/// The engine resolves by the flag and never reads the body, so a caller who
/// spells it as a payload field lands wherever the flag pointed. Saying so is
/// the difference between a fixable mistake and a project brought up on the
/// wrong machine.
#[tokio::test]
async fn naming_another_daemon_in_the_payload_is_refused() {
    isolate_state();
    let port = spawn_engine().await;
    let _daemon = start_daemon_named(port, "pc-a").await;

    let error = call_in(
        port,
        Some("pc-a"),
        "compose::list",
        json!({ "namespace": "pc-b" }),
    )
    .await
    .expect_err("a call that named another daemon must not be served here");

    assert!(error.contains("WRONG_DAEMON"), "unexpected error: {error}");
    // The message carries the invocation that would have worked.
    assert!(error.contains("--namespace pc-b"), "unexpected: {error}");

    // Naming the daemon it actually reached is fine, and is how a script keeps
    // itself honest.
    call_in(
        port,
        Some("pc-a"),
        "compose::list",
        json!({ "namespace": "pc-a" }),
    )
    .await
    .expect("agreeing with the daemon it reached is not an error");
}

/// Verifies pre-spawn delivery, explicit IDs, and first-boot registration across two namespaces.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn configuration_names_isolate_projects_and_deliver_overrides_before_spawn() {
    isolate_state();
    let storage = tempfile::tempdir().unwrap();
    let port = spawn_engine_with_configuration_in(true, Some(storage.path())).await;
    let daemon = start_daemon_named(port, "config-supervisor").await;
    let mut children = Vec::new();
    let mut projects = Vec::new();
    let mut names = Vec::new();

    for (namespace, port_number) in [("orders", 3213), ("billing", 3313)] {
        let tmp = tempfile::tempdir().unwrap();
        let file = project(
            tmp.path(),
            &format!(
                r#"
namespace: {namespace}
startup_timeout: 5s
stop_timeout: 100ms
required_default: true
containers:
  console:
    worker: path://./workers/console
    config_override:
      http_port: {port_number}
    scripts:
      run: 'printf "%s" "$III_CONFIG_NAME" > config-name; test -z "$III_CONFIG" || exit 42; touch started; sleep 30'
  fresh:
    worker: path://./workers/fresh
    scripts:
      run: 'printf "%s" "$III_CONFIG_NAME" > config-name; test -z "$III_CONFIG" && touch no-config; touch started; sleep 30'
  explicit:
    worker: path://./workers/explicit
    config_name: {namespace}-custom
    config_override:
      http_port: 9999
    scripts:
      run: 'printf "%s" "$III_CONFIG_NAME" > config-name; test -z "$III_CONFIG" || exit 42; touch started; sleep 30'
"#
            ),
            &["console", "fresh", "explicit"],
        );
        let compose = ComposeFile::load(&file).unwrap();
        let name = compose.containers["console"]
            .resolved_config_name(namespace, "console")
            .unwrap();
        // A previous boot left a port and another field. The override wins only
        // for the port; a container without an override must retain its value.
        let legacy = match namespace {
            "orders" => "orders-console-946b336ce90783a6",
            "billing" => "billing-console-bc411c07ff6fa1aa",
            _ => unreachable!(),
        };
        for id in [legacy, &format!("{namespace}-custom")] {
            call(
                port,
                "configuration::register",
                json!({
                    "id": id, "name": "fixture", "description": "fixture", "schema": {},
                    "initial_value": { "http_port": 3113, "retained": true, "raw": "${TOKEN}", "zero": 0, "empty": null },
                    "metadata": { "manual": true }
                }),
            )
            .await
            .unwrap();
        }
        let explicit_path = storage.path().join(format!("{namespace}-custom.yaml"));
        let explicit_bytes = std::fs::read(&explicit_path).unwrap();
        let explicit_modified = std::fs::metadata(&explicit_path)
            .unwrap()
            .modified()
            .unwrap();
        let console_started = tmp.path().join("workers/console/started");
        let fresh_started = tmp.path().join("workers/fresh/started");
        let explicit_started = tmp.path().join("workers/explicit/started");
        let up = call_in(
            port,
            Some("config-supervisor"),
            "compose::up",
            json!({ "file": file }),
        );
        let ready = async {
            wait_for_start_markers(&[&console_started, &fresh_started, &explicit_started]).await;
            ["console", "fresh", "explicit"].map(|key| register_test_worker(port, namespace, key))
        };
        let (result, workers) = tokio::join!(up, ready);
        let result = result.unwrap();
        assert_eq!(result["status"], "ok", "{result}");
        children.extend(workers);

        let delivered_name =
            std::fs::read_to_string(tmp.path().join("workers/console/config-name")).unwrap();
        assert_eq!(delivered_name, name);
        let delivered = call(port, "configuration::get", json!({"id": name, "raw": true}))
            .await
            .unwrap()["value"]
            .clone();
        assert_eq!(
            delivered,
            json!({ "http_port": port_number, "retained": true, "raw": "${TOKEN}", "zero": 0, "empty": null })
        );
        let stored = saved_configuration(storage.path(), &name);
        let base = json!({ "http_port": 3113, "retained": true, "raw": "${TOKEN}", "zero": 0, "empty": null });
        assert_eq!(
            stored["value"], base,
            "runtime override must not be persisted"
        );
        assert!(
            call(
                port,
                "configuration::get",
                json!({ "id": legacy, "raw": true })
            )
            .await
            .unwrap_err()
            .contains("NOT_FOUND")
        );
        let metadata = call(port, "configuration::schema", json!({ "id": name }))
            .await
            .unwrap();
        assert_eq!(metadata["metadata"], json!({"manual": true}));
        // Metadata registration still retains the persistent base, not the override.
        call(
            port,
            "configuration::register",
            json!({
                "id": name, "name": "Console", "description": "worker schema", "schema": {}
            }),
        )
        .await
        .unwrap();
        assert_eq!(saved_configuration(storage.path(), &name)["value"], base);

        let fresh_name =
            std::fs::read_to_string(tmp.path().join("workers/fresh/config-name")).unwrap();
        assert_eq!(
            fresh_name,
            compose.containers["fresh"]
                .resolved_config_name(namespace, "fresh")
                .unwrap()
        );
        assert!(tmp.path().join("workers/fresh/no-config").exists());
        assert!(
            call(port, "configuration::get", json!({ "id": fresh_name }))
                .await
                .unwrap_err()
                .contains("NOT_FOUND")
        );
        // The name is usable on the very first registration without a seed file.
        call(
            port,
            "configuration::register",
            json!({
                "id": fresh_name, "name": "Fresh", "description": "first boot", "schema": {},
                "initial_value": { "seeded": true }
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            call(port, "configuration::get", json!({ "id": fresh_name }))
                .await
                .unwrap()["value"],
            json!({ "seeded": true })
        );

        assert_eq!(
            std::fs::read_to_string(tmp.path().join("workers/explicit/config-name")).unwrap(),
            format!("{namespace}-custom")
        );
        let explicit = call(
            port,
            "configuration::get",
            json!({"id": format!("{namespace}-custom"), "raw": true}),
        )
        .await
        .unwrap()["value"]
            .clone();
        assert_eq!(
            explicit,
            json!({ "http_port": 9999, "retained": true, "raw": "${TOKEN}", "zero": 0, "empty": null })
        );
        assert_eq!(std::fs::read(&explicit_path).unwrap(), explicit_bytes);
        assert_eq!(
            std::fs::metadata(&explicit_path)
                .unwrap()
                .modified()
                .unwrap(),
            explicit_modified
        );
        names.push((name, 3113));
        projects.push(tmp);
    }
    assert_ne!(names[0].0, names[1].0);
    for (name, expected_port) in names {
        assert_eq!(
            saved_configuration(storage.path(), &name)["value"]["http_port"],
            expected_port
        );
    }
    assert!(
        call(port, "configuration::get", json!({ "id": "console" }))
            .await
            .unwrap_err()
            .contains("NOT_FOUND")
    );
    daemon.shutdown().await;
    for worker in children {
        worker.shutdown_async().await;
    }
}

/// A configuration worker that cannot answer fails even an implicitly named container.
///
/// The other half of the rule that lets a first boot through. An entry nobody
/// has registered yet is not a failure — the worker is what creates it. An
/// entry compose cannot *read* is, because starting the container would mean
/// booting it on defaults nobody asked for.
///
/// The engine here has no configuration worker at all, so the call fails as
/// `function_not_found` — an error, and pointedly not `NOT_FOUND`.
#[tokio::test(flavor = "multi_thread")]
async fn a_configuration_that_cannot_be_read_stops_the_container() {
    isolate_state();
    let port = spawn_engine_with_configuration(false).await;
    let daemon = start_daemon(port).await;

    let tmp = tempfile::tempdir().unwrap();
    let file = project(
        tmp.path(),
        r#"
namespace: orders
startup_timeout: 2s
stop_timeout: 1s
required_default: true
containers:
  database:
    worker: path://./workers/database
    scripts:
      run: "sleep 30"
"#,
        &["database"],
    );

    let result = call(
        port,
        "compose::up",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("compose::up answers even when it fails");

    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(
        result["error"]["code"], "CONFIG_MIGRATION_FAILED",
        "{result}"
    );
    assert!(
        result.get("containers").is_none(),
        "mutation leaked internals: {result}"
    );
    // Not mistaken for a first boot, which is the case that must proceed.
    let status = call(
        port,
        "compose::status",
        json!({ "file": file.to_str().unwrap() }),
    )
    .await
    .expect("status after failed up");
    assert_ne!(status["containers"][0]["state"], "ready", "{status}");

    daemon.shutdown().await;
}

/// The real bridge delegates migration and keeps raw templates after relay events.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_migration_uses_remote_authority_and_preserves_raw_cache() {
    use iii::function::FunctionResult;
    use iii::workers::configuration::structs::{
        ConfigurationGetInput, ConfigurationMigrateInput, MigrateAction,
    };
    use iii::workers::configuration::{ConfigurationWorker, adapters::bridge::BridgeAdapter};
    isolate_state();
    let port = spawn_engine().await;
    let raw = json!({"token": "${BRIDGE_MIGRATION_TOKEN:fallback}", "enabled": false, "zero": 0, "empty": null});
    call(
        port,
        "configuration::register",
        json!({
            "id": "legacy", "name": "Manual", "description": "Retained", "schema": {},
            "initial_value": raw, "metadata": {"manual": true},
        }),
    )
    .await
    .unwrap();
    let local_engine = Arc::new(Engine::new());
    let bridge = Arc::new(
        BridgeAdapter::new(format!("ws://127.0.0.1:{port}"))
            .await
            .unwrap(),
    );
    let local = ConfigurationWorker::for_test(local_engine, bridge);
    local.initialize().await.unwrap();
    let input = ConfigurationMigrateInput {
        caller_worker_id: None,
        from_id: "legacy".into(),
        to_id: "readable".into(),
    };
    let FunctionResult::Success(out) = local.migrate_fn(input.clone()).await else {
        panic!("bridge migration failed")
    };
    assert_eq!(out.action, MigrateAction::Migrated);
    assert_eq!(out.entry.unwrap().value, raw);
    // Let the asynchronous remote event relay complete: it must not replace
    // the raw snapshot with the expanded event's `fallback` string.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let FunctionResult::Success(got) = local
        .get_fn(ConfigurationGetInput {
            id: "readable".into(),
            raw: true,
            caller_worker_id: None,
        })
        .await
    else {
        panic!("local raw get failed")
    };
    assert_eq!(got.value, raw);
    assert!(matches!(
        local
            .get_fn(ConfigurationGetInput {
                id: "legacy".into(),
                raw: true,
                caller_worker_id: None,
            })
            .await,
        FunctionResult::Failure(_)
    ));
    assert_eq!(
        call(
            port,
            "configuration::get",
            json!({"id": "readable", "raw": true})
        )
        .await
        .unwrap()["value"],
        raw
    );
    let FunctionResult::Success(out) = local.migrate_fn(input).await else {
        panic!("bridge repeat failed")
    };
    assert_eq!(out.action, MigrateAction::Preserved);
    // The local mirror has not seen these ids. Only the remote authority may
    // decide whether migration can replace a target created by another caller.
    for (id, value) in [
        ("second-legacy", json!({"source": true})),
        ("second-target", json!(null)),
    ] {
        call(port, "configuration::register", json!({
            "id": id, "name": "Remote", "description": "Remote", "schema": {}, "initial_value": value,
        })).await.unwrap();
    }
    let FunctionResult::Success(out) = local
        .migrate_fn(ConfigurationMigrateInput {
            caller_worker_id: None,
            from_id: "second-legacy".into(),
            to_id: "second-target".into(),
        })
        .await
    else {
        panic!("remote source priority failed")
    };
    assert_eq!(out.action, MigrateAction::Migrated);
    assert_eq!(out.entry.unwrap().value, json!({"source": true}));
    assert_eq!(
        call(
            port,
            "configuration::get",
            json!({"id": "second-target", "raw": true})
        )
        .await
        .unwrap()["value"],
        json!({"source": true})
    );
    local.destroy().await.unwrap();
}

/// The bridge observes the remote engine's `configuration::on-updated`: a
/// change made on the remote engine reaches the local listeners as an event
/// that names the entry and carries no value, and the local worker's GET
/// returns the new value, which the bridge reads from the remote engine.
#[tokio::test(flavor = "multi_thread")]
async fn bridge_relays_remote_configuration_changes_to_local_listeners() {
    use iii::function::FunctionResult;
    use iii::workers::configuration::structs::{ConfigurationEventType, ConfigurationGetInput};
    use iii::workers::configuration::{ConfigurationWorker, adapters::bridge::BridgeAdapter};
    isolate_state();
    let port = spawn_engine().await;
    call(
        port,
        "configuration::register",
        json!({
            "id": "relayed", "name": "Relayed", "description": "Remote", "schema": {},
            "initial_value": {"n": 0},
        }),
    )
    .await
    .unwrap();
    let local_engine = Arc::new(Engine::new());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    local_engine.configuration_listeners.listen(
        "test",
        "relayed",
        &[ConfigurationEventType::Updated],
        Arc::new(move |event| {
            let _ = tx.send(event.clone());
        }),
    );
    let bridge = Arc::new(
        BridgeAdapter::new(format!("ws://127.0.0.1:{port}"))
            .await
            .unwrap(),
    );
    let local = ConfigurationWorker::for_test(local_engine, bridge);
    local.initialize().await.unwrap();

    // The remote observer becomes active asynchronously: set the same value
    // until one change is relayed. Every set is an update event, so whichever
    // set's event arrives, the value it stands for is `{"n": 1}`.
    let mut relayed = None;
    for _ in 1..=40 {
        call(
            port,
            "configuration::set",
            json!({"id": "relayed", "value": {"n": 1}}),
        )
        .await
        .unwrap();
        if let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            relayed = Some(event);
            break;
        }
    }
    let event = relayed.expect("a remote change reaches the local listeners");
    assert_eq!(event.id, "relayed");
    assert_eq!(event.event_type, ConfigurationEventType::Updated);
    let wire = serde_json::to_value(&event).unwrap();
    assert!(wire.get("old_value").is_none(), "{wire}");
    assert!(wire.get("new_value").is_none(), "{wire}");
    let FunctionResult::Success(got) = local
        .get_fn(ConfigurationGetInput {
            id: "relayed".into(),
            raw: false,
            caller_worker_id: None,
        })
        .await
    else {
        panic!("local get failed")
    };
    assert_eq!(got.value, json!({ "n": 1 }));
    local.destroy().await.unwrap();
}

/// Every start merges the current GET value; removing an override does not restore disk.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn runtime_override_merges_current_value_and_survives_removal_until_replaced() {
    isolate_state();
    let storage = tempfile::tempdir().unwrap();
    let port = spawn_engine_with_configuration_in(true, Some(storage.path())).await;
    let tmp = tempfile::tempdir().unwrap();
    let id = "runtime-api";
    call(
        port,
        "configuration::register",
        json!({
            "id": id, "name": "API", "description": "test", "schema": {},
            "initial_value": {"b": 1}
        }),
    )
    .await
    .unwrap();
    for (index, expected) in [2, 2, 2, 9].into_iter().enumerate() {
        // A fresh supervisor reads the edited declaration instead of its cached project.
        let supervisor = format!("runtime-supervisor-{index}");
        let daemon = start_daemon_named(port, &supervisor).await;
        let mut declaration = json!({
            "namespace": "runtime-cycle", "startup_timeout": "5s", "stop_timeout": "100ms",
            "required_default": true,
            "containers": {"api": {
                "worker": "path://./workers/api", "config_name": id,
                "scripts": {"run": format!("test -z \"$III_CONFIG\" || exit 42; touch started-{index}; sleep 30")}
            }}
        });
        if index < 2 {
            declaration["containers"]["api"]["config_override"] = json!({"b": 2});
        } else if index == 3 {
            declaration["containers"]["api"]["config_override"] = json!({"b": 9});
        }
        let file = project(
            tmp.path(),
            &serde_yaml::to_string(&declaration).unwrap(),
            &["api"],
        );
        let started = tmp.path().join(format!("workers/api/started-{index}"));
        let up = call_in(
            port,
            Some(&supervisor),
            "compose::up",
            json!({"file": file}),
        );
        let ready = async {
            wait_for_start_markers(&[&started]).await;
            register_test_worker(port, "runtime-cycle", "api")
        };
        let (up, child) = tokio::join!(up, ready);
        assert_eq!(up.unwrap()["status"], "ok");
        assert_eq!(
            call(port, "configuration::get", json!({"id": id}))
                .await
                .unwrap()["value"],
            json!({"b": expected})
        );
        let base = if index == 0 { 1 } else { 3 };
        assert_eq!(
            saved_configuration(storage.path(), id)["value"],
            json!({"b": base})
        );
        if index == 0 {
            call(
                port,
                "configuration::set",
                json!({"id": id, "value": {"b": 3}}),
            )
            .await
            .unwrap();
            assert_eq!(
                call(port, "configuration::get", json!({"id": id}))
                    .await
                    .unwrap()["value"],
                json!({"b": 3})
            );
        }
        child.shutdown_async().await;
        call_in(
            port,
            Some(&supervisor),
            "compose::down",
            json!({"file": file}),
        )
        .await
        .unwrap();
        assert_eq!(
            call(port, "configuration::get", json!({"id": id}))
                .await
                .unwrap()["value"],
            json!({"b": if index == 0 { 3 } else { expected }})
        );
        daemon.shutdown().await;
    }
}

/// An override-only first boot injects a value, never a snapshot file or stored entry.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn override_only_start_leaves_persistent_configuration_directory_empty() {
    isolate_state();
    let storage = tempfile::tempdir().unwrap();
    let port = spawn_engine_with_configuration_in(true, Some(storage.path())).await;
    let daemon = start_daemon_named(port, "override-supervisor").await;
    let tmp = tempfile::tempdir().unwrap();
    let file = project(
        tmp.path(),
        r#"
namespace: override-only
startup_timeout: 5s
stop_timeout: 100ms
required_default: true
containers:
  api:
    worker: path://./workers/api
    config_override:
      enabled: false
      count: 0
      token: ${TOKEN}
    scripts:
      run: 'test -z "$III_CONFIG" || exit 42; touch started; sleep 30'
"#,
        &["api"],
    );
    let started = tmp.path().join("workers/api/started");
    let up = call_in(
        port,
        Some("override-supervisor"),
        "compose::up",
        json!({"file": file}),
    );
    let ready = async {
        wait_for_start_markers(&[&started]).await;
        register_test_worker(port, "override-only", "api")
    };
    let (result, child) = tokio::join!(up, ready);
    assert_eq!(result.unwrap()["status"], "ok");
    let delivered = call(
        port,
        "configuration::get",
        json!({"id": "override-only-api", "raw": true}),
    )
    .await
    .unwrap()["value"]
        .clone();
    assert_eq!(
        delivered,
        json!({"enabled": false, "count": 0, "token": "${TOKEN}"})
    );
    assert!(!storage.path().join("override-only-api.yaml").exists());
    assert_eq!(std::fs::read_dir(storage.path()).unwrap().count(), 0);
    daemon.shutdown().await;
    child.shutdown_async().await;
}

/// Pre-namespace entries belong only to default and replace generated destinations.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn bare_config_replaces_default_destination_and_preserves_backup() {
    isolate_state();
    for (namespace, target_exists) in [("default", false), ("default", true), ("orders", false)] {
        let storage = tempfile::tempdir().unwrap();
        let port = spawn_engine_with_configuration_in(true, Some(storage.path())).await;
        let daemon = start_daemon_named(port, "bare-supervisor").await;
        let raw = json!({"token": "${TOKEN}", "enabled": false, "count": 0, "empty": null});
        call(
            port,
            "configuration::register",
            json!({
                "id": "state", "name": "Manual", "description": "Retained", "schema": {},
                "initial_value": raw, "metadata": {"manual": true},
            }),
        )
        .await
        .unwrap();
        let target = format!("{namespace}-state");
        if target_exists {
            call(
                port,
                "configuration::register",
                json!({
                    "id": target, "name": "Target", "description": "Wins", "schema": {},
                    "initial_value": {"target": true},
                }),
            )
            .await
            .unwrap();
        }
        let before = std::fs::read(storage.path().join("state.yaml")).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let file = project(
            tmp.path(),
            &format!(
                r#"
namespace: {namespace}
startup_timeout: 5s
stop_timeout: 100ms
required_default: true
containers:
  state:
    worker: path://./workers/state
    scripts:
      run: 'test -z "$III_CONFIG" || exit 42; touch started; sleep 30'
"#
            ),
            &["state"],
        );
        let started = tmp.path().join("workers/state/started");
        let up = call_in(
            port,
            Some("bare-supervisor"),
            "compose::up",
            json!({"file": file}),
        );
        let ready = async {
            wait_for_start_markers(&[&started]).await;
            register_test_worker(port, namespace, "state")
        };
        let (result, child) = tokio::join!(up, ready);
        assert_eq!(result.unwrap()["status"], "ok");
        if namespace == "default" {
            let expected = raw.clone();
            let delivered = call(
                port,
                "configuration::get",
                json!({"id": target, "raw": true}),
            )
            .await
            .unwrap()["value"]
                .clone();
            assert_eq!(delivered, expected);
            assert_eq!(
                call(
                    port,
                    "configuration::get",
                    json!({"id": target, "raw": true})
                )
                .await
                .unwrap()["value"],
                expected
            );
            let entry: Value = serde_yaml::from_slice(
                &std::fs::read(storage.path().join(format!("{target}.yaml"))).unwrap(),
            )
            .unwrap();
            assert_eq!(entry["id"], target);
            {
                assert_eq!(entry["metadata"], json!({"manual": true}));
                assert!(!storage.path().join("state.yaml").exists());
                assert!(
                    call(
                        port,
                        "configuration::get",
                        json!({"id": "state", "raw": true})
                    )
                    .await
                    .unwrap_err()
                    .contains("NOT_FOUND")
                );
            }
        } else {
            assert!(!storage.path().join(format!("{target}.yaml")).exists());
        }
        if namespace == "default" {
            let backups: Vec<_> = std::fs::read_dir(storage.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "bak"))
                .collect();
            assert_eq!(backups.len(), 1);
            let backup: Value =
                serde_yaml::from_slice(&std::fs::read(&backups[0]).unwrap()).unwrap();
            assert_eq!(backup["value"], raw);
            assert_eq!(std::fs::read(&backups[0]).unwrap(), before);
        }
        if namespace != "default" {
            assert_eq!(
                std::fs::read(storage.path().join("state.yaml")).unwrap(),
                before
            );
        }
        daemon.shutdown().await;
        child.shutdown_async().await;
    }
}

/// An old authority may accept migrate but still implement target-wins.
/// Both callers must reject it before invoking that mutating function.
#[tokio::test(flavor = "multi_thread")]
async fn migration_rejects_unknown_authority_contract_before_writing() {
    use iii::workers::configuration::adapters::{ConfigurationAdapter, bridge::BridgeAdapter};
    use std::sync::atomic::{AtomicUsize, Ordering};
    isolate_state();
    for advertised in [
        None,
        Some(json!({})),
        Some(json!({"source_priority_archive_revision": 0})),
    ] {
        let port = spawn_engine_with_configuration(false).await;
        let authority = register_test_worker(port, "default", "old-authority");
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        authority.register_function(
            "configuration::migrate",
            RegisterFunction::new_async(move |_input: Value| {
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"action": "preserved", "entry": null}))
                }
            }),
        );
        if let Some(capabilities) = advertised {
            authority.register_function(
                "configuration::migration-capabilities",
                RegisterFunction::new_async(move |_input: Value| {
                    let capabilities = capabilities.clone();
                    async move { Ok(capabilities) }
                }),
            );
        }
        let address = format!("ws://127.0.0.1:{port}");
        let compose =
            iii_compose::engine::EngineClient::connect(&address, "compatibility-test", "default");
        assert_eq!(
            compose
                .migrate_config("old", "new")
                .await
                .unwrap_err()
                .code(),
            "CONFIG_MIGRATION_FAILED"
        );
        let bridge = BridgeAdapter::new(address).await.unwrap();
        let error = bridge.migrate("old", "new").await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("upgrade remote configuration authority")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        bridge.destroy().await.unwrap();
        authority.shutdown_async().await;
    }
}

// `iii compose --up --take-over`: two copies of one project, each in its own directory, sharing
// only the engine. Both are the real `iii compose` process, and each container is this test
// binary running `take_over_fixture_worker`.

/// Not a test: the worker the take-over tests run as a container, when `FIXTURE_COPY` is set.
/// `<name>::who` answers which copy of the project runs it, after the payload's `ms`.
#[tokio::test(flavor = "multi_thread")]
async fn take_over_fixture_worker() {
    use std::io::Write;
    let Ok(copy) = std::env::var("FIXTURE_COPY") else {
        return;
    };
    let var = |name: &str| std::env::var(name).expect("set by compose");
    let name = var("III_WORKER_NAME");
    let pid = std::process::id();
    let mut starts = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("starts")
        .unwrap();
    writeln!(starts, "{pid}").unwrap();
    let failing = std::env::var("FIXTURE_FAIL").unwrap_or_default();
    let starts_here = std::fs::read_to_string("starts").unwrap().lines().count();
    if failing == name || (failing.strip_prefix("once:") == Some(name.as_str()) && starts_here > 1)
    {
        std::process::exit(3);
    }
    // Long enough for a test to disturb a take-over before anything can move.
    let late = failing.strip_prefix("late:");
    let away = failing.strip_prefix("away:");
    let slow = failing.strip_prefix("slow:") == Some(name.as_str())
        || late.or(away).is_some_and(|other| other != name);
    let dies = failing.strip_prefix("dies:") == Some(name.as_str());
    if slow || dies {
        tokio::time::sleep(Duration::from_secs(8)).await;
    }
    if dies {
        std::process::exit(3);
    }
    if failing.strip_prefix("hang:") == Some(name.as_str()) {
        std::future::pending::<()>().await;
    }
    let port = var("III_URL").rsplit(':').next().unwrap().parse().unwrap();
    let client = register_test_worker(port, &var("III_NAMESPACE"), &name);
    let name_here = name.clone();
    let function = std::env::var("FIXTURE_FUNCTION").ok();
    let function = function.filter(|function| !function.is_empty());
    client.register_function(
        format!("{}::who", function.unwrap_or(name)),
        RegisterFunction::new_async(move |input: Value| {
            let copy = copy.clone();
            async move {
                let ms = input["ms"].as_u64().unwrap_or_default();
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok::<_, iii_sdk::Error>(json!(copy))
            }
        }),
    );
    if late == Some(name_here.as_str()) {
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        std::process::exit(3);
    }
    if away == Some(name_here.as_str()) {
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        client.shutdown_async().await;
    }
    // A test asks it to leave the engine and go on running.
    while !std::path::Path::new("leave").exists() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    client.shutdown_async().await;
    std::future::pending::<()>().await;
}

/// A running `iii compose --up` of one copy of the project: `api`, and `web` after it.
struct ProjectCopy {
    name: &'static str,
    dir: tempfile::TempDir,
    daemon: tokio::process::Child,
}

impl ProjectCopy {
    fn start(port: u16, namespace: &str, name: &'static str, flags: &[&str]) -> Self {
        Self::start_failing(port, namespace, name, flags, "", true)
    }

    /// `failing` names a container whose process exits instead of registering, or never does
    /// with `hang:` before the name, or registers and, before the others are ready, exits with
    /// `late:` or leaves the engine and goes on running with `away:`. With `background`, the shell that starts each waits beside it. `required` is what
    /// both containers are. With `allowed_effects`, both have `fx.allowed_effects`, and with `unlimited:` before the
    /// name, that one's process does not get them. With `vm`, the file puts both in a VM.
    fn start_failing(
        port: u16,
        namespace: &str,
        name: &'static str,
        flags: &[&str],
        failing: &str,
        required: bool,
    ) -> Self {
        let containers = [("api", "api"), ("web", "web")];
        Self::start_with(port, namespace, name, flags, failing, required, &containers)
    }

    /// `containers` are `(key, function prefix)`; each starts after the first.
    fn start_with(
        port: u16,
        namespace: &str,
        name: &'static str,
        flags: &[&str],
        failing: &str,
        required: bool,
        containers: &[(&str, &str)],
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = Self::write(dir.path(), namespace, name, failing, required, containers);
        Self::start_file(port, name, flags, dir, &file)
    }

    /// Runs `file`, in `dir`.
    fn start_file(
        port: u16,
        name: &'static str,
        flags: &[&str],
        dir: tempfile::TempDir,
        file: &std::path::Path,
    ) -> Self {
        let log = std::fs::File::create(dir.path().join("daemon.log")).unwrap();
        let daemon = tokio::process::Command::new(env!("CARGO_BIN_EXE_iii"))
            .args(["compose", "--up"])
            .args(flags)
            .args(["--engine", &format!("ws://127.0.0.1:{port}")])
            .arg("--file")
            .arg(file)
            .env_remove("III_URL")
            .env_remove("III_NAMESPACE")
            .env("III_TELEMETRY_ENABLED", "false")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .expect("spawn iii compose");
        Self { name, dir, daemon }
    }

    /// The compose file of one copy, in `dir`.
    fn write(
        dir: &std::path::Path,
        namespace: &str,
        name: &str,
        failing: &str,
        required: bool,
        containers: &[(&str, &str)],
    ) -> std::path::PathBuf {
        let exe = std::env::current_exe().unwrap();
        // A crash that is not restarted stops what starts after it at once.
        let condition = if namespace == "take-over-exit" || namespace == "take-over-dies-late-no" {
            "\"no\""
        } else {
            "on-failure"
        };
        let beside = match failing == "background" {
            true => " & wait",
            false => "",
        };
        let unlimited = failing.strip_prefix("unlimited:");
        let allowed_effects = match failing == "allowed_effects" || unlimited.is_some() {
            true => "    fx: {allowed_effects: [read-only]}\n",
            false => "",
        };
        let container = |key: &str, function: &str, more: &str| {
            let without = match unlimited == Some(key) {
                true => "env -u III_FX ",
                false => "",
            };
            let fixture = format!("--exact take_over_fixture_worker --nocapture{beside}");
            // With `vm`, the first runs its manifest's command and the others one of their own.
            let scripts = match (failing == "vm", key == containers[0].0) {
                (true, true) => format!(
                    "      build: iii call sandbox::build worker={key}\n      \
                     run: iii call sandbox::start worker={key}\n"
                ),
                (true, false) => format!(
                    "      build: iii call sandbox::build worker={key}\n      \
                     run: \"iii call sandbox::start worker={key} 'command={exe} {fixture}'\"\n",
                    exe = exe.display(),
                ),
                _ => format!(
                    "      run: \"{without}'{exe}' {fixture}\"\n",
                    exe = exe.display()
                ),
            };
            format!(
                r#"  {key}:
    worker: path://./workers/{key}
    config_name: {namespace}-{key}
    config_override:
      copy: {name}
{more}{allowed_effects}    restart:
      condition: {condition}
      max_attempts: 1
    environment:
      FIXTURE_COPY: {name}
      FIXTURE_FAIL: "{failing}"
      FIXTURE_FUNCTION: "{function}"
    scripts:
{scripts}"#,
            )
        };
        let path = project(
            dir,
            &format!(
                "namespace: {namespace}\nrequired_default: {required}\nstartup_timeout: 30s\n\
                 stop_timeout: 10s\ncontainers:\n{}",
                containers
                    .iter()
                    .enumerate()
                    .map(|(i, (key, function))| {
                        let after = format!("    start_after: [{}]\n", containers[0].0);
                        container(key, function, if i == 0 { "" } else { &after })
                    })
                    .collect::<String>()
                    + &failing
                        .strip_prefix("package:")
                        .map(|host| {
                            format!(
                                "  never:\n    worker: package://{host}/never\n    \
                                 version: \"1.0.0\"\n"
                            )
                        })
                        .unwrap_or_default(),
            ),
            &containers.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
        );
        if failing == "vm" {
            for (key, _) in containers {
                let manifest = format!(
                    "runtime: {{base_image: python}}\nscripts:\n  start: {} --exact \
                     take_over_fixture_worker --nocapture\n",
                    exe.display()
                );
                std::fs::write(dir.join(format!("workers/{key}/iii.worker.yaml")), manifest)
                    .unwrap();
            }
        }
        path
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("daemon.log")).unwrap_or_default()
    }

    /// The pids of every process started for `container`.
    fn starts(&self, container: &str) -> Vec<i32> {
        let starts = self
            .dir
            .path()
            .join("workers")
            .join(container)
            .join("starts");
        std::fs::read_to_string(starts)
            .unwrap_or_default()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect()
    }

    async fn exit(&mut self) -> std::process::ExitStatus {
        tokio::time::timeout(Duration::from_secs(60), self.daemon.wait())
            .await
            .unwrap_or_else(|_| panic!("copy {} did not exit:\n{}", self.name, self.log()))
            .unwrap()
    }

    async fn stop(&mut self) {
        let pid = self.daemon.id().expect("running").to_string();
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap();
        assert!(self.exit().await.success(), "{}", self.log());
    }
}

/// Stands between a copy and the engine, so that a test can drop what goes through it, or put
/// another engine behind it.
struct Proxy {
    port: u16,
    upstream: tokio::sync::watch::Sender<(u16, u32)>,
}

impl Proxy {
    async fn to(engine: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (upstream, watched) = tokio::sync::watch::channel((engine, 0));
        tokio::spawn(async move {
            while let Ok((mut from, _)) = listener.accept().await {
                let mut watched = watched.clone();
                tokio::spawn(async move {
                    let (engine, _) = *watched.borrow_and_update();
                    let Ok(mut to) = tokio::net::TcpStream::connect(("127.0.0.1", engine)).await
                    else {
                        return;
                    };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut from, &mut to) => {}
                        _ = watched.changed() => {}
                    }
                });
            }
        });
        Self { port, upstream }
    }

    /// Drops every connection; they may dial again.
    fn cut(&self) {
        self.upstream.send_modify(|(_, cuts)| *cuts += 1);
    }

    /// Puts `engine` behind, dropping every connection to the last. Port 9 is no engine at all.
    fn point_at(&self, engine: u16) {
        self.upstream.send_modify(|to| *to = (engine, to.1 + 1));
    }

    /// The engine restarts: a new one, that knows nothing of the last.
    async fn restart_engine(&self) {
        let engine = spawn_engine().await;
        self.upstream.send_modify(|to| *to = (engine, to.1 + 1));
    }
}

/// Waits until `copy` has started a process for `container`.
async fn started(copy: &ProjectCopy, container: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while copy.starts(container).is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "{}", copy.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A call of `function` that takes `ms`, sent once `b` starts its workers: nothing has moved yet,
/// and the time that `b` needed until then does not count.
async fn held_call(
    seen: &Arc<Observed>,
    b: &ProjectCopy,
    function: &'static str,
    ms: u64,
) -> tokio::task::JoinHandle<Result<Value, String>> {
    started(b, "api").await;
    let seen = seen.clone();
    tokio::spawn(async move { seen.call(function, json!({ "ms": ms })).await })
}

/// Every one of `functions` is answered by `copy` within the minute.
async fn answer(seen: &Observed, functions: &[&str], copy: &str, log: &dyn Fn() -> String) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    for function in functions {
        loop {
            let answered = seen.call(&format!("{function}::who"), json!({})).await;
            if answered == Ok(json!(copy)) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{function}: {answered:?}\n{}",
                log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// `a`'s connections drop while `b` is still starting: `a` comes back and goes on, whether `b`
/// then takes over or gives up.
async fn dropped_in_phase_one(namespace: &str, failing: &str) {
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(through.port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start_failing(port, namespace, "b", &["--take-over"], failing, true);
    started(&b, "web").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    through.cut();
    // Back, and still the one serving, well before `b` is ready.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let logs = || format!("--- a\n{}\n--- b\n{}", a.log(), b.log());
    for worker in ["api", "web"] {
        let who = seen.call(&format!("{worker}::who"), json!({})).await;
        assert_eq!(who, Ok(json!("a")), "{}", logs());
    }
    if failing.starts_with("dies") {
        assert!(!b.exit().await.success(), "{}", b.log());
        seen.wait_for(&a).await;
        a.stop().await;
    } else {
        seen.wait_for(&b).await;
        a.stop().await;
        seen.wait_for(&b).await;
        b.stop().await;
    }
    seen.client.shutdown_async().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_waits_while_the_first_copy_reconnects_and_then_succeeds() {
    isolate_state();
    dropped_in_phase_one("take-over-drop", "slow:web").await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_that_fails_after_the_first_copy_reconnected_leaves_it_serving() {
    isolate_state();
    dropped_in_phase_one("take-over-drop-fail", "dies:web").await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_gives_up_when_the_engine_restarts_before_anything_moves() {
    isolate_state();
    let namespace = "take-over-restart";
    let through = Proxy::to(spawn_engine().await).await;
    let seen = Observed::new(through.port, namespace);
    let mut a = ProjectCopy::start(through.port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start_failing(
        through.port,
        namespace,
        "b",
        &["--take-over"],
        "slow:web",
        true,
    );
    started(&b, "web").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    through.restart_engine().await;
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(b.log().contains("TAKE_OVER_ENGINE_LOST"), "{}", b.log());
    seen.wait_for(&a).await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_leaves_no_worker_unserved_when_the_engine_restarts_while_moving() {
    isolate_state();
    let namespace = "take-over-restart-late";
    let through = Proxy::to(spawn_engine().await).await;
    let seen = Arc::new(Observed::new(through.port, namespace));
    let mut a = ProjectCopy::start(through.port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start(through.port, namespace, "b", &["--take-over"]);
    // `api` hands over only once this call is answered: `web` is still waiting.
    let held = held_call(&seen, &b, "api::who", 8_000).await;
    let logs = || format!("--- a\n{}\n--- b\n{}", a.log(), b.log());
    answer(&seen, &["api"], "b", &logs).await;
    through.restart_engine().await;
    let _ = held.await;
    tokio::time::sleep(Duration::from_secs(20)).await;
    let logs = format!("--- a\n{}\n--- b\n{}", a.log(), b.log());
    for worker in ["api", "web"] {
        let who = seen.call(&format!("{worker}::who"), json!({})).await;
        assert!(who.is_ok(), "{worker}: {who:?}\n{logs}");
    }
    let _ = a.daemon.kill().await;
    let _ = b.daemon.kill().await;
    seen.client.shutdown_async().await;
}

/// `web` is now called `site`, and still registers `web::who`: moving it would take two names at
/// once, so nothing moves.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_refuses_a_function_that_changes_worker() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-renamed";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let containers = [("api", "api"), ("site", "web")];
    let mut b = ProjectCopy::start_with(
        port,
        namespace,
        "b",
        &["--take-over"],
        "",
        true,
        &containers,
    );
    assert!(!b.exit().await.success(), "{}", b.log());
    let log = b.log();
    for said in ["FUNCTION_CHANGES_WORKER", "web::who", "site", "web"] {
        assert!(log.contains(said), "{said}: {log}");
    }
    seen.answered_by(&a).await.expect("the running copy");
    a.stop().await;
    seen.client.shutdown_async().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_keeps_what_only_one_copy_has() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-differs";
    let seen = Observed::new(port, namespace);
    let first = [("api", "api"), ("web", "web"), ("old", "old")];
    let mut a = ProjectCopy::start_with(port, namespace, "a", &[], "", true, &first);
    let logs = || a.log();
    answer(&seen, &["api", "web", "old"], "a", &logs).await;
    let second = [("api", "api"), ("web", "web"), ("new", "new")];
    let mut b = ProjectCopy::start_with(port, namespace, "b", &["--take-over"], "", true, &second);
    let logs = || format!("--- a\n{}\n--- b\n{}", a.log(), b.log());
    answer(&seen, &["api", "web", "new"], "b", &logs).await;
    answer(&seen, &["old"], "a", &logs).await;
    a.stop().await;
    answer(&seen, &["api", "web", "new"], "b", &|| b.log()).await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// A worker of the second copy that crashes is started again, whatever the first one still runs
/// of the same name.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_restarts_a_crashed_worker_beside_the_one_left_running() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-crash";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let flags = ["--take-over", "--leave-running", "api"];
    let mut b = ProjectCopy::start(port, namespace, "b", &flags);
    seen.wait_for(&b).await;
    kill9(b.starts("api")[0]);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(b.starts("api").len(), 2, "{}", b.log());
    seen.answered_by(&b).await.expect("restarted");
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// `web` cannot be moved once `api` has been: the take-over ends failed, says which worker the
/// other copy keeps, and that copy goes on running it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_that_cannot_move_every_worker_says_so() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-incomplete";
    let seen = Arc::new(Observed::new(port, namespace));
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b =
        ProjectCopy::start_failing(port, namespace, "b", &["--take-over"], "once:web", true);
    let held = held_call(&seen, &b, "api::who", 8_000).await;
    let logs = || b.log();
    answer(&seen, &["api"], "b", &logs).await;
    kill9(b.starts("web")[0]);
    let _ = held.await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !b.log().contains("TAKE_OVER_INCOMPLETE") {
        assert!(tokio::time::Instant::now() < deadline, "{}", b.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    answer(&seen, &["web"], "a", &|| b.log()).await;
    answer(&seen, &["api"], "b", &|| b.log()).await;
    a.stop().await;
    let pid = b.daemon.id().unwrap().to_string();
    std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(!b.exit().await.success(), "{}", b.log());
    seen.client.shutdown_async().await;
}

/// The first copy, taken over, loses the engine for a moment: what did not move stays.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_taken_over_keeps_what_did_not_move_when_it_loses_the_engine() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-cut-kept";
    let through = Proxy::to(port).await;
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(through.port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start_failing(port, namespace, "b", &["--take-over"], "web", false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !a.log().contains("took this one over") {
        assert!(tokio::time::Instant::now() < deadline, "{}", b.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    through.cut();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(alive(a.starts("web")[0]), "{}", a.log());
    answer(&seen, &["web"], "a", &|| a.log()).await;
    answer(&seen, &["api"], "b", &|| b.log()).await;
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// A replacement that dies after its name moved, while the old process drains: the old one is
/// stopped all the same.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_stops_the_old_worker_when_the_new_one_dies_while_it_drains() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-dies-late";
    let seen = Arc::new(Observed::new(port, namespace));
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    let held = held_call(&seen, &b, "api::who", 8_000).await;
    answer(&seen, &["api"], "b", &|| b.log()).await;
    kill9(b.starts("api")[0]);
    assert_eq!(held.await.unwrap(), Ok(json!("a")));
    answer(&seen, &["api", "web"], "b", &|| b.log()).await;
    eventually_dead(a.starts("api")[0]).await;
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// A replaced process left running that exits before the first copy knows it was taken over
/// does not take down the workers that start after it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_worker_that_exits_takes_nothing_with_it() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-exit";
    let seen = Arc::new(Observed::new(port, namespace));
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let flags = ["--take-over", "--leave-running", "api"];
    let mut b = ProjectCopy::start(port, namespace, "b", &flags);
    // `web` hands over only once this is answered, so `compose` has not moved.
    let held = held_call(&seen, &b, "web::who", 9_000).await;
    answer(&seen, &["api"], "b", &|| b.log()).await;
    kill9(a.starts("api")[0]);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!held.is_finished(), "{}", b.log());
    assert!(alive(a.starts("web")[0]), "{}", a.log());
    assert_eq!(held.await.unwrap(), Ok(json!("a")), "{}", a.log());
    seen.wait_for(&b).await;
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// The engine restarts while the second copy is still installing: it has no worker yet, and it
/// takes nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_gives_up_when_the_engine_restarts_while_it_prepares() {
    isolate_state();
    let namespace = "take-over-restart-early";
    let engine = spawn_engine().await;
    let through = Proxy::to(engine).await;
    let other = Proxy::to(engine).await;
    let seen = Observed::new(through.port, namespace);
    let mut a = ProjectCopy::start(through.port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    // Accepts, and says nothing.
    let registry = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let never = format!("package:{}", registry.local_addr().unwrap());
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_failing(other.port, namespace, "b", &flags, &never, true);
    let _asked = tokio::time::timeout(Duration::from_secs(30), registry.accept())
        .await
        .expect("b asks for its package");
    // The second copy is back first.
    let restarted = spawn_engine().await;
    through.point_at(9);
    other.point_at(restarted);
    tokio::time::sleep(Duration::from_secs(4)).await;
    through.point_at(restarted);
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(b.log().contains("TAKE_OVER_ENGINE_LOST"), "{}", b.log());
    seen.wait_for(&a).await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// With nothing to take over, losing the engine for a moment is what it is to any `--up`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_with_nothing_running_survives_losing_the_engine() {
    isolate_state();
    let namespace = "take-over-cold-blip";
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let seen = Observed::new(port, namespace);
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_failing(through.port, namespace, "b", &flags, "slow:web", true);
    started(&b, "web").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    through.cut();
    seen.wait_for(&b).await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// Without `compose::list` there is no telling which functions change worker.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_refuses_to_go_on_without_the_running_copy_list() {
    isolate_state();
    let namespace = "take-over-no-list";
    let port = spawn_engine_listening(true, None, Some(&["compose::list"])).await;
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    // Not `wait_for`, which asks `compose::list` too.
    answer(&seen, &["api", "web"], "a", &|| a.log()).await;
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(b.log().contains("TAKE_OVER_UNCHECKED"), "{}", b.log());
    answer(&seen, &["api", "web"], "a", &|| a.log()).await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// A running copy that answers nothing from the start, as one whose machine was lost: it is not
/// asked for a minute, since its names leave the engine by then.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_soon_gives_up_on_a_running_copy_that_never_answers() {
    isolate_state();
    let namespace = "take-over-silent";
    let port = spawn_engine().await;
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    signal(&a, "-STOP");
    let began = std::time::Instant::now();
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    let gave_up = !b.exit().await.success();
    let took = began.elapsed();
    signal(&a, "-CONT");
    assert!(gave_up, "{}", b.log());
    assert!(b.log().contains("TAKE_OVER_UNCHECKED"), "{}", b.log());
    // Three questions of 10 s each, and the start of the workers.
    assert!(took < Duration::from_secs(45), "{took:?}: {}", b.log());
    seen.answered_by(&a).await.expect("the running copy");
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// A function the running copy's own worker was refused changes nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_of_a_file_whose_workers_register_the_same_function() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-same-function";
    let seen = Observed::new(port, namespace);
    let containers = [("api", "api"), ("web", "api")];
    let mut a = ProjectCopy::start_with(port, namespace, "a", &[], "", true, &containers);
    answer(&seen, &["api"], "a", &|| a.log()).await;
    started(&a, "web").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_with(port, namespace, "b", &flags, "", true, &containers);
    answer(&seen, &["api"], "b", &|| b.log()).await;
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// As [`take_over_stops_the_old_worker_when_the_new_one_dies_while_it_drains`], with no restart
/// policy to start the new one again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_starts_again_a_worker_that_dies_while_the_old_one_drains() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-dies-late-no";
    let seen = Arc::new(Observed::new(port, namespace));
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    let held = held_call(&seen, &b, "api::who", 8_000).await;
    answer(&seen, &["api"], "b", &|| b.log()).await;
    kill9(b.starts("api")[0]);
    assert_eq!(held.await.unwrap(), Ok(json!("a")));
    answer(&seen, &["api", "web"], "b", &|| b.log()).await;
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// The running workers were started by `compose::up` on a daemon that answers in another
/// namespace than the file names: the second copy has no daemon to take over.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_refuses_workers_of_a_daemon_in_another_namespace() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-elsewhere";
    let seen = Observed::new(port, namespace);
    let daemon = start_daemon_named(port, "take-over-bare").await;
    let dir = tempfile::tempdir().unwrap();
    let containers = [("api", "api"), ("web", "web")];
    let file = ProjectCopy::write(dir.path(), namespace, "a", "", true, &containers);
    let file = file.to_str().unwrap();
    call_in(
        port,
        Some("take-over-bare"),
        "compose::up",
        json!({ "file": file }),
    )
    .await
    .expect("up");
    answer(&seen, &["api", "web"], "a", &String::new).await;
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    assert!(!b.exit().await.success(), "{}", b.log());
    let log = b.log();
    for said in ["TAKE_OVER_NO_DAEMON", "take-over-bare"] {
        assert!(log.contains(said), "{said}: {log}");
    }
    assert!(b.starts("api").is_empty(), "{log}");
    answer(&seen, &["api", "web"], "a", &String::new).await;
    call_in(
        port,
        Some("take-over-bare"),
        "compose::down",
        json!({ "file": file }),
    )
    .await
    .expect("down");
    daemon.shutdown().await;
    seen.client.shutdown_async().await;
}

/// `api` is refused `shared::who`, which `web` serves. The new copy takes it out of `web` and
/// moves `api` first: it would be left with neither.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_refuses_a_refused_function_that_its_owner_no_longer_registers() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-refused-owner";
    let seen = Observed::new(port, namespace);
    let before = [("web", "shared"), ("api", "shared")];
    let mut a = ProjectCopy::start_with(port, namespace, "a", &[], "", true, &before);
    answer(&seen, &["shared"], "a", &|| a.log()).await;
    started(&a, "api").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = [("api", "shared"), ("web", "web")];
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_with(port, namespace, "b", &flags, "", true, &after);
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(b.log().contains("FUNCTION_CHANGES_WORKER"), "{}", b.log());
    answer(&seen, &["shared"], "a", &|| a.log()).await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// The engine restarts while the workers move and gives the second copy the daemon's name: it
/// stops asking for it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_stops_asking_for_the_name_it_has() {
    isolate_state();
    let namespace = "take-over-has-name";
    let engine = spawn_engine().await;
    let through = Proxy::to(engine).await;
    let other = Proxy::to(engine).await;
    let seen = Arc::new(Observed::new(through.port, namespace));
    let mut a = ProjectCopy::start(through.port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start(other.port, namespace, "b", &["--take-over"]);
    let held = held_call(&seen, &b, "api::who", 8_000).await;
    answer(&seen, &["api"], "b", &|| b.log()).await;
    let restarted = spawn_engine().await;
    through.point_at(9);
    other.point_at(restarted);
    tokio::time::sleep(Duration::from_secs(4)).await;
    through.point_at(restarted);
    let _ = held.await;
    tokio::time::sleep(Duration::from_secs(50)).await;
    assert!(!b.log().contains("still answers"), "{}", b.log());
    answer(&seen, &["api", "web"], "b", &|| b.log()).await;
    let _ = a.daemon.kill().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// The engine restarts while a `start-first` replacement is starting, and the replacement is
/// back first: the running worker is refused from then on, so both are started again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_start_first_restart_that_meets_an_engine_restart_starts_the_worker_again() {
    isolate_state();
    let namespace = "start-first-restarted";
    let engine = spawn_engine().await;
    let of_daemon = Proxy::to(engine).await;
    let of_old = Proxy::to(engine).await;
    let daemon = start_daemon(of_daemon.port).await;
    let tmp = tempfile::tempdir().unwrap();
    let (file, starts, old) =
        start_first_project(of_old.port, &daemon, tmp.path(), namespace, "true").await;
    let restart = tokio::spawn(call_in(
        of_old.port,
        None,
        "compose::restart",
        json!({ "file": file.to_str().unwrap(), "worker": "api" }),
    ));
    wait_for_attempts(&starts, 2).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let restarted = spawn_engine().await;
    of_old.point_at(9);
    of_daemon.point_at(restarted);
    let new = register_answering_worker(restarted, namespace, "new");
    // Each stands for a process, and leaves with it.
    let leaves_with = |worker: iii_sdk::IIIClient, pid| {
        tokio::spawn(async move {
            while alive(pid) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            worker.shutdown_async().await;
        })
    };
    let new = leaves_with(new, pids(&starts)[1]);
    let old = leaves_with(old, pids(&starts)[0]);
    tokio::time::sleep(Duration::from_secs(4)).await;
    of_old.point_at(restarted);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    while pids(&starts).len() < 3 {
        assert!(tokio::time::Instant::now() < deadline, "not started again");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let third = register_answering_worker(restarted, namespace, "third");
    wait_for_worker_state(&daemon, namespace, "api", true).await;
    let who = call_in(restarted, Some(namespace), "api::who", json!({})).await;
    assert_eq!(who, Ok(json!("third")));

    restart.abort();
    new.abort();
    old.abort();
    third.shutdown_async().await;
    daemon.shutdown().await;
}

fn kill9(pid: i32) {
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
}

/// What an operator, or another worker, sees of the project.
struct Observed {
    client: iii_sdk::IIIClient,
    namespace: String,
}

impl Observed {
    fn new(port: u16, namespace: &str) -> Self {
        Self {
            client: register_test_worker(port, "default", &format!("observer-{namespace}")),
            namespace: namespace.to_string(),
        }
    }

    async fn call(&self, function: &str, payload: Value) -> Result<Value, String> {
        let request = CallRequest {
            function_id: function.to_string(),
            payload,
            action: None,
            timeout_ms: Some(20_000),
        };
        self.client
            .call(request.namespace(&self.namespace))
            .await
            .map_err(|error| error.to_string())
    }

    /// Both workers and `compose::*` answered by `copy`, or what answered instead.
    async fn answered_by(&self, copy: &ProjectCopy) -> Result<(), String> {
        for worker in ["api", "web"] {
            let who = self.call(&format!("{worker}::who"), json!({})).await?;
            if who != json!(copy.name) {
                return Err(format!("{worker} is {who}"));
            }
        }
        let listed = self.call("compose::list", json!({})).await?.to_string();
        let dir = copy.dir.path().canonicalize().unwrap();
        if !listed.contains(dir.to_str().unwrap()) {
            return Err(format!("compose::list answered {listed}"));
        }
        Ok(())
    }

    async fn wait_for(&self, copy: &ProjectCopy) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while let Err(seen) = self.answered_by(copy).await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "copy {} never ran the project: {seen}\n{}",
                copy.name,
                copy.log()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn configuration(&self, key: &str) -> Value {
        let request = CallRequest {
            function_id: "configuration::get".to_string(),
            payload: json!({ "id": format!("{}-{key}", self.namespace), "raw": true }),
            action: None,
            timeout_ms: Some(10_000),
        };
        self.client.call(request).await.unwrap()["value"].clone()
    }
}

async fn eventually_dead(pid: i32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while alive(pid) {
        assert!(tokio::time::Instant::now() < deadline, "{pid} still runs");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Copy `b` takes over from `a`, then `c` from `b`, under a steady stream of calls: none fails.
/// What was replaced is stopped, with nothing reported as a crash.
async fn taken_over_twice(port: u16, namespace: &str, flags: &[&str], failing: &str) {
    let seen = Arc::new(Observed::new(port, namespace));
    let take_over = [flags, &["--take-over"]].concat();
    let copy =
        |name, flags| ProjectCopy::start_failing(port, namespace, name, flags, failing, true);
    let mut a = copy("a", flags);
    seen.wait_for(&a).await;

    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stream = tokio::spawn({
        let (seen, done) = (seen.clone(), done.clone());
        async move {
            let mut calls = 0;
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                for function in ["api::who", "web::who", "compose::list"] {
                    if let Err(error) = seen.call(function, json!({})).await {
                        panic!("call {calls} to {function} failed: {error}");
                    }
                    calls += 1;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            calls
        }
    });

    let mut b = copy("b", &take_over);
    seen.wait_for(&b).await;
    for key in ["api", "web"] {
        assert_eq!(seen.configuration(key).await, json!({ "copy": "b" }));
        eventually_dead(a.starts(key)[0]).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !a.log().contains("took this one over") {
        assert!(tokio::time::Instant::now() < deadline, "{}", a.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!b.log().contains("took this one over"), "{}", b.log());
    assert!(!a.log().contains("exited"), "{}", a.log());
    assert_eq!((a.starts("api").len(), a.starts("web").len()), (1, 1));

    let mut c = copy("c", &take_over);
    seen.wait_for(&c).await;
    for key in ["api", "web"] {
        eventually_dead(b.starts(key)[0]).await;
    }
    a.stop().await;
    b.stop().await;
    seen.answered_by(&c).await.expect("nothing is lost");

    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let calls = stream.await.expect("no call failed");
    assert!(calls > 100, "{calls}");
    c.stop().await;
    seen.client.shutdown_async().await;
}

/// What was replaced is stopped as soon as it has moved, whatever a worker that starts after it
/// is still answering, and that call is answered.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_stops_a_worker_before_a_call_on_one_after_it_ends() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-busy";
    let seen = Arc::new(Observed::new(port, namespace));
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    let held = held_call(&seen, &b, "web::who", 9_000).await;
    eventually_dead(a.starts("api")[0]).await;
    assert!(!held.is_finished(), "{}", b.log());
    assert!(alive(a.starts("web")[0]), "{}", a.log());
    assert_eq!(held.await.unwrap(), Ok(json!("a")));
    eventually_dead(a.starts("web")[0]).await;
    seen.wait_for(&b).await;
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// What `--leave-running` names is replaced and goes on running: it is not stopped, and one that
/// dies afterwards is not started again over the copy that has its name.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_leaves_running_what_it_is_told_to() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-leave";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;

    let flags = ["--take-over", "--leave-running", "api"];
    let mut b = ProjectCopy::start(port, namespace, "b", &flags);
    seen.wait_for(&b).await;
    eventually_dead(a.starts("web")[0]).await;
    let left = a.starts("api")[0];
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(alive(left), "{}", a.log());

    kill9(left);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(a.starts("api").len(), 1, "{}", a.log());
    seen.answered_by(&b)
        .await
        .expect("the copy that has the names");
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// `--config-function` has the last word on what a worker is configured with, so the running copy
/// never sees what only the second copy's file says; what it refuses moves nothing; and a start that
/// fails puts back what was there, whatever the function answers by then.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_writes_the_configuration_the_config_function_answers() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-config";
    let seen = Arc::new(Observed::new(port, namespace));
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let refuses = Arc::new(AtomicBool::new(false));
    let host = Arc::new(std::sync::Mutex::new("host"));
    seen.client.register_function(
        "host::config",
        RegisterFunction::new({
            let (asked, refuses, host) = (asked.clone(), refuses.clone(), host.clone());
            move |input: Value| {
                let entry = (input["id"].clone(), input["value"].clone());
                asked.lock().unwrap().push(entry);
                match refuses.load(SeqCst) {
                    true => Err(iii_sdk::Error::Handler("not now".into())),
                    false => Ok(json!({ "value": { "copy": *host.lock().unwrap() } })),
                }
            }
        }),
    );
    let mut a = ProjectCopy::start(port, namespace, "a", &["--config-function", "host::config"]);
    seen.wait_for(&a).await;

    let done = Arc::new(AtomicBool::new(false));
    let reads = tokio::spawn({
        let (seen, done) = (seen.clone(), done.clone());
        async move {
            while !done.load(SeqCst) {
                assert_eq!(seen.configuration("api").await, json!({ "copy": "host" }));
            }
        }
    });
    let flags = ["--take-over", "--config-function", "host::config"];
    refuses.store(true, SeqCst);
    let mut refused = ProjectCopy::start(port, namespace, "refused", &flags);
    assert!(!refused.exit().await.success(), "{}", refused.log());
    for said in ["CONFIG_FETCH_FAILED", "host::config", "not now"] {
        assert!(refused.log().contains(said), "{said}: {}", refused.log());
    }
    seen.answered_by(&a).await.expect("the running copy");

    refuses.store(false, SeqCst);
    let mut b = ProjectCopy::start(port, namespace, "b", &flags);
    seen.wait_for(&b).await;
    done.store(true, SeqCst);
    reads.await.expect("only what the function answered");
    for key in ["api", "web"] {
        let entry = (json!(format!("{namespace}-{key}")), json!({ "copy": "b" }));
        assert!(asked.lock().unwrap().contains(&entry), "{entry:?}");
    }
    a.stop().await;

    *host.lock().unwrap() = "later";
    let mut fails = ProjectCopy::start_failing(port, namespace, "fails", &flags, "web", true);
    assert!(!fails.exit().await.success(), "{}", fails.log());
    for key in ["api", "web"] {
        let now = seen.configuration(key).await;
        assert_eq!(now, json!({ "copy": "host" }), "{key}\n{}", fails.log());
    }
    seen.answered_by(&b).await.expect("the running copy");
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// The running copy does not stop what was replaced: the take-over goes on, and that copy stops
/// it when it is told to stop.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_goes_on_when_the_replaced_worker_is_not_stopped() {
    isolate_state();
    let port = spawn_engine_listening(true, None, Some(&["compose::down-alone"])).await;
    let namespace = "take-over-refused";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;

    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    seen.wait_for(&b).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !b.log().contains("did not stop it") {
        assert!(tokio::time::Instant::now() < deadline, "{}", b.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let left = [a.starts("api")[0], a.starts("web")[0]];
    assert!(left.iter().all(|pid| alive(*pid)), "{}", a.log());
    a.stop().await;
    for pid in left {
        eventually_dead(pid).await;
    }
    seen.answered_by(&b).await.expect("nothing is lost");
    b.stop().await;
    seen.client.shutdown_async().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_fails_no_call_and_a_third_copy_takes_over_in_turn() {
    isolate_state();
    let port = spawn_engine().await;
    taken_over_twice(port, "take-over", &[], "").await;
}

/// With `--no-vm`, workers that the file puts in a VM are processes of the host, so a copy starts
/// beside the running one and takes them over as any other. Two of one VM cannot run at once.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_fails_no_call_to_the_vm_workers_of_a_host_without_vms() {
    isolate_state();
    let port = spawn_engine().await;
    taken_over_twice(port, "take-over-no-vm", &["--no-vm"], "vm").await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_works_on_an_rbac_listener() {
    isolate_state();
    let port = spawn_engine_listening(true, None, Some(&[])).await;
    taken_over_twice(port, "take-over-rbac", &[], "").await;
}

/// One worker of the second copy does not start: the first is as it was, configuration included.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_with_one_failing_worker_moves_nothing() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-fails";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    // Changed since it started, as a worker does through `configuration::set`.
    for (function, more) in [
        (
            "configuration::register",
            json!({ "name": "api", "description": "", "schema": {} }),
        ),
        (
            "configuration::set",
            json!({ "value": { "copy": "a, changed" } }),
        ),
    ] {
        let mut payload = more;
        payload["id"] = json!(format!("{namespace}-api"));
        let request = CallRequest {
            function_id: function.to_string(),
            payload,
            action: None,
            timeout_ms: Some(10_000),
        };
        seen.client.call(request).await.unwrap();
    }

    let mut b = ProjectCopy::start_failing(port, namespace, "b", &["--take-over"], "web", true);
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(b.log().contains("web"), "{}", b.log());
    let replacement = b.starts("api")[0];
    eventually_dead(replacement).await;

    seen.answered_by(&a).await.expect("the running copy");
    assert_eq!(
        seen.configuration("api").await,
        json!({ "copy": "a, changed" })
    );
    assert_eq!(seen.configuration("web").await, json!({ "copy": "a" }));
    assert_eq!((a.starts("api").len(), a.starts("web").len()), (1, 1));
    assert!(!a.log().contains("took this one over"), "{}", a.log());

    // And nothing is left in the way of the next one.
    let mut c = ProjectCopy::start(port, namespace, "c", &["--take-over"]);
    seen.wait_for(&c).await;
    a.stop().await;
    c.stop().await;
    seen.client.shutdown_async().await;
}

/// iii fx: a name moves only to a worker that the engine holds the `fx.allowed_effects` of, and that are
/// those of the running worker. Else the first copy stays as it was.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_moves_no_name_to_a_worker_that_ignores_its_effect_sets() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-allowed_effects";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start_failing(port, namespace, "a", &[], "allowed_effects", true);
    seen.wait_for(&a).await;

    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_failing(port, namespace, "b", &flags, "unlimited:web", true);
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(
        b.log().contains("FX_ALLOWED_EFFECTS_NOT_APPLIED"),
        "{}",
        b.log()
    );
    seen.answered_by(&a).await.expect("the running copy");
    assert_eq!((a.starts("api").len(), a.starts("web").len()), (1, 1));

    let mut c = ProjectCopy::start_failing(port, namespace, "c", &flags, "allowed_effects", true);
    seen.wait_for(&c).await;
    for name in ["api", "web"] {
        let request = CallRequest {
            function_id: "engine::workers::info".to_string(),
            payload: json!({ "name": name, "namespace": namespace }),
            action: None,
            timeout_ms: Some(10_000),
        };
        let info = seen.client.call(request).await.unwrap();
        let effect_set = &info["worker"]["fx"]["allowed_effects"][0]["name"];
        assert_eq!(effect_set, "read-only", "{info}");
    }
    a.stop().await;

    // Without the effect sets: the worker of `c` keeps its name and its limits.
    let mut d = ProjectCopy::start(port, namespace, "d", &flags);
    assert!(!d.exit().await.success(), "{}", d.log());
    assert!(d.log().contains("TAKE_OVER_FX_CHANGED"), "{}", d.log());
    assert!(d.starts("api").is_empty(), "{}", d.log());
    seen.answered_by(&c).await.expect("the running copy");
    c.stop().await;
    seen.client.shutdown_async().await;
}

/// Interrupted while a replacement is still starting: as a failure, nothing moved.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_interrupted_before_anything_moves_leaves_the_first_copy() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-interrupted";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;

    let mut b =
        ProjectCopy::start_failing(port, namespace, "b", &["--take-over"], "hang:web", true);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while b.starts("web").is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "{}", b.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    b.stop().await;
    eventually_dead(b.starts("api")[0]).await;
    eventually_dead(b.starts("web")[0]).await;
    seen.answered_by(&a).await.expect("the running copy");
    assert_eq!(seen.configuration("api").await, json!({ "copy": "a" }));
    assert_eq!(seen.configuration("web").await, json!({ "copy": "a" }));
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// A worker that is not `required` and does not start keeps its name where it is, and the rest is
/// taken over, as a first start goes on without it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_goes_on_without_a_failing_worker_that_is_not_required() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-optional";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;

    let mut b = ProjectCopy::start_failing(port, namespace, "b", &["--take-over"], "web", false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while seen.call("api::who", json!({})).await != Ok(json!("b")) {
        assert!(tokio::time::Instant::now() < deadline, "{}", b.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(seen.call("web::who", json!({})).await, Ok(json!("a")));
    assert_eq!(seen.configuration("web").await, json!({ "copy": "a" }));
    assert_eq!(seen.configuration("api").await, json!({ "copy": "b" }));
    // `api` is stopped in `a` alone: `web`, which starts after it, stays and is supervised.
    eventually_dead(a.starts("api")[0]).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !a.log().contains("took this one over") {
        assert!(tokio::time::Instant::now() < deadline, "{}", a.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    kill9(a.starts("web")[0]);
    while a.starts("web").len() < 2 || seen.call("web::who", json!({})).await != Ok(json!("a")) {
        assert!(tokio::time::Instant::now() < deadline, "{}", a.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    b.stop().await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// A replacement that dies once another worker has already moved is started again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_retries_a_worker_that_dies_while_others_move() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-retry";
    let seen = Arc::new(Observed::new(port, namespace));
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    // `api` hands over only once this call is answered: `web` is still waiting.
    let held = held_call(&seen, &b, "api::who", 8_000).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while seen.call("api::who", json!({})).await != Ok(json!("b")) {
        assert!(tokio::time::Instant::now() < deadline, "{}", b.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let waiting = b.starts("web")[0];
    kill9(waiting);
    assert_eq!(held.await.unwrap(), Ok(json!("a")));
    seen.wait_for(&b).await;
    assert_eq!(b.starts("web").len(), 2, "{}", b.log());
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_with_nothing_running_is_a_plain_up() {
    isolate_state();
    let port = spawn_engine().await;
    let seen = Observed::new(port, "take-over-alone");
    let mut a = ProjectCopy::start(port, "take-over-alone", "a", &["--take-over"]);
    seen.wait_for(&a).await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// An engine that does not let compose hand over: the second copy waits for the first to leave.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_without_the_handover_function_waits_for_the_names() {
    isolate_state();
    let port = spawn_engine_listening(true, None, Some(&["engine::workers::handover"])).await;
    let namespace = "take-over-refused";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !b.log().contains("waiting for") {
        assert!(tokio::time::Instant::now() < deadline, "{}", b.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    seen.answered_by(&a).await.expect("the running copy");
    assert!(b.starts("api").is_empty(), "{}", b.log());
    a.stop().await;
    seen.wait_for(&b).await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// The copy that was taken over loses the engine: it stops its workers and does not come back for
/// their names.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_taken_over_that_loses_the_engine_stops_its_workers() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-cut";
    // Copy `a` reaches the engine through this, so the test can cut it off.
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let through = proxy.local_addr().unwrap().port();
    let (cut, cutting) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        while let Ok((mut from, _)) = proxy.accept().await {
            let mut cutting = cutting.clone();
            tokio::spawn(async move {
                if *cutting.borrow() {
                    return;
                }
                let mut to = tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .unwrap();
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut from, &mut to) => {}
                    _ = cutting.changed() => {}
                }
            });
        }
    });

    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(through, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let flags = [
        "--take-over",
        "--leave-running",
        "api",
        "--leave-running",
        "web",
    ];
    let mut b = ProjectCopy::start(port, namespace, "b", &flags);
    seen.wait_for(&b).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !a.log().contains("took this one over") {
        assert!(tokio::time::Instant::now() < deadline, "{}", a.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let left = [a.starts("api")[0], a.starts("web")[0]];
    cut.send(true).unwrap();
    for pid in left {
        eventually_dead(pid).await;
    }
    seen.answered_by(&b)
        .await
        .expect("the copy that has the names");
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// Waits until `copy` has said `said`.
async fn says(copy: &ProjectCopy, said: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !copy.log().contains(said) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{said}: {}",
            copy.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn terminate(copy: &ProjectCopy) {
    signal(copy, "-TERM");
}

/// To the daemon alone: its workers are other processes.
fn signal(copy: &ProjectCopy, signal: &str) {
    let pid = copy.daemon.id().expect("running").to_string();
    std::process::Command::new("kill")
        .args([signal, &pid])
        .status()
        .unwrap();
}

/// A replacement that was ready and dies before the others are takes nothing from the running
/// copy, nor do they.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_moves_nothing_when_a_ready_replacement_dies() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-late";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b =
        ProjectCopy::start_failing(port, namespace, "b", &["--take-over"], "late:api", true);
    assert!(!b.exit().await.success(), "{}", b.log());
    seen.answered_by(&a).await.expect("the running copy");
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// As [`take_over_moves_nothing_when_a_ready_replacement_dies`], with one that only loses its
/// connection: its process says nothing, and moving a name to it would leave it unserved.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_moves_nothing_when_a_ready_replacement_leaves_the_engine() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-away";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b =
        ProjectCopy::start_failing(port, namespace, "b", &["--take-over"], "away:api", true);
    assert!(!b.exit().await.success(), "{}", b.log());
    seen.answered_by(&a).await.expect("the running copy");
    assert_eq!(seen.configuration("api").await, json!({ "copy": "a" }));
    assert_eq!(seen.configuration("web").await, json!({ "copy": "a" }));
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// One that is not `required` stays with the running copy, and the rest is taken over.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_leaves_a_worker_that_left_the_engine_when_it_is_not_required() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-away-optional";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b =
        ProjectCopy::start_failing(port, namespace, "b", &["--take-over"], "away:api", false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while seen.call("web::who", json!({})).await != Ok(json!("b")) {
        assert!(tokio::time::Instant::now() < deadline, "{}", b.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(seen.call("api::who", json!({})).await, Ok(json!("a")));
    assert_eq!(seen.configuration("api").await, json!({ "copy": "a" }));
    eventually_dead(b.starts("api")[0]).await;
    b.stop().await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// Copy `a`, and copy `b` taking it over through `through`, caught between the last check of its
/// workers and the first move: its `web`, not required, left the engine, and takes its whole
/// `stop_timeout` to be stopped. `api`, required, is ready, and nothing has moved.
#[cfg(unix)]
async fn take_over_stopping_web(
    port: u16,
    through: u16,
    namespace: &str,
    seen: &Observed,
) -> (ProjectCopy, ProjectCopy) {
    let containers = [("web", "web"), ("api", "api")];
    let a = ProjectCopy::start_with(port, namespace, "a", &[], "", true, &containers);
    seen.wait_for(&a).await;
    let dir = tempfile::tempdir().unwrap();
    let file = ProjectCopy::write(dir.path(), namespace, "b", "away:web", true, &containers);
    let text = std::fs::read_to_string(&file).unwrap();
    // `web` is the first: its shell says when it is asked to stop, and it does not.
    let exe = format!("'{}'", std::env::current_exe().unwrap().display());
    let text = text
        .replacen("workers/web\n", "workers/web\n    required: false\n", 1)
        .replacen(
            &format!("run: \"{exe} --exact take_over_fixture_worker --nocapture\""),
            &format!(
                "run: \"(trap '' TERM; exec {exe} --exact take_over_fixture_worker --nocapture) \
                 & trap 'touch ../../stopping' TERM; while :; do sleep 0.1; done\""
            ),
            1,
        );
    std::fs::write(&file, text).unwrap();
    let b = ProjectCopy::start_file(through, "b", &["--take-over"], dir, &file);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !b.dir.path().join("stopping").exists() {
        assert!(tokio::time::Instant::now() < deadline, "{}", b.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!a.log().contains("took this one over"), "{}", a.log());
    (a, b)
}

/// Nothing of `a` moved: it serves both workers with its own processes and configuration.
#[cfg(unix)]
async fn untouched(seen: &Observed, a: &ProjectCopy) {
    for worker in ["api", "web"] {
        let who = seen.call(&format!("{worker}::who"), json!({})).await;
        assert_eq!(who, Ok(json!("a")), "{worker}: {}", a.log());
        assert_eq!(seen.configuration(worker).await, json!({ "copy": "a" }));
        assert!(alive(a.starts(worker)[0]), "{worker}: {}", a.log());
    }
}

/// The connection drops for a moment while a worker is being given up, after the checks.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_moves_nothing_when_the_engine_drops_just_before_the_moves() {
    isolate_state();
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let namespace = "take-over-last-drop";
    let seen = Observed::new(port, namespace);
    let (mut a, mut b) = take_over_stopping_web(port, through.port, namespace, &seen).await;
    through.cut();
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(b.log().contains("TAKE_OVER_ENGINE_LOST"), "{}", b.log());
    untouched(&seen, &a).await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_interrupted_just_before_the_moves_leaves_the_first_copy() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-last-stop";
    let seen = Observed::new(port, namespace);
    let (mut a, mut b) = take_over_stopping_web(port, port, namespace, &seen).await;
    b.stop().await;
    untouched(&seen, &a).await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// A `required` replacement that was ready leaves the engine, and goes on running, before anything
/// moves.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_moves_nothing_when_a_replacement_leaves_just_before_the_moves() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-last-left";
    let seen = Observed::new(port, namespace);
    let (mut a, mut b) = take_over_stopping_web(port, port, namespace, &seen).await;
    std::fs::write(b.dir.path().join("workers/api/leave"), "").unwrap();
    assert!(!b.exit().await.success(), "{}", b.log());
    untouched(&seen, &a).await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// A `required` worker that the running copy has none of starts without a handover: one that died
/// since it was ready stops the take-over all the same.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_moves_nothing_when_a_new_worker_dies_after_it_was_ready() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-new-dies";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let containers = [("api", "api"), ("web", "web"), ("extra", "extra")];
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_with(
        port,
        namespace,
        "b",
        &flags,
        "late:extra",
        true,
        &containers,
    );
    assert!(!b.exit().await.success(), "{}", b.log());
    untouched(&seen, &a).await;
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// The running copy reconnects while the other prepares: it still learns that it was taken over.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_reconnected_learns_that_it_was_taken_over() {
    isolate_state();
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let of_b = Proxy::to(port).await;
    let namespace = "take-over-told";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(through.port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_failing(of_b.port, namespace, "b", &flags, "slow:web", true);
    started(&b, "web").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    through.cut();
    seen.wait_for(&b).await;
    says(&a, "took this one over").await;
    // Nobody took over the other one, which goes on when its connection drops.
    tokio::time::sleep(Duration::from_secs(3)).await;
    a.stop().await;
    assert!(!b.log().contains("took this one over"), "{}", b.log());
    of_b.cut();
    tokio::time::sleep(Duration::from_secs(4)).await;
    seen.wait_for(&b).await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// The daemon that runs has other projects and no copy of this one: it keeps its name.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_leaves_the_daemon_of_another_project_alone() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-other";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let other = [("other", "other")];
    let mut b = ProjectCopy::start_with(port, namespace, "b", &["--take-over"], "", true, &other);
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(b.log().contains("DAEMON_ALREADY_SERVING"), "{}", b.log());
    seen.answered_by(&a).await.expect("the running copy");
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// The running daemon has more projects in the namespace: the copy is compared with its own.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_finds_its_project_among_those_of_the_daemon() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-among";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    // Several, so that one is listed first whatever the order.
    let mut others = Vec::new();
    for key in ["x1", "x2", "x3", "x4", "x5"] {
        let dir = tempfile::tempdir().unwrap();
        let file = ProjectCopy::write(dir.path(), namespace, "x", "", true, &[(key, key)]);
        // Served a moment after the workers of the first project are.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while let Err(error) = seen.call("compose::up", json!({ "file": file })).await {
            assert!(tokio::time::Instant::now() < deadline, "{error}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        others.push(dir);
    }
    let renamed = [("api", "api"), ("site", "web")];
    let mut b = ProjectCopy::start_with(port, namespace, "b", &["--take-over"], "", true, &renamed);
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(b.log().contains("FUNCTION_CHANGES_WORKER"), "{}", b.log());
    seen.answered_by(&a).await.expect("the running copy");
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// A daemon whose engine is away notices each time it comes back, and stops when told to.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_never_waits_for_an_engine_that_is_away() {
    isolate_state();
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let namespace = "engine-away";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(through.port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    for back in 1..=4 {
        through.point_at(9);
        tokio::time::sleep(Duration::from_millis(2_600)).await;
        through.point_at(port);
        // The connection's own backoff, on a machine that runs the other tests too.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while a.log().matches("engine connection restored").count() < back {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{back}: {}",
                a.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        seen.wait_for(&a).await;
    }
    through.point_at(9);
    tokio::time::sleep(Duration::from_secs(3)).await;
    terminate(&a);
    let api = a.starts("api")[0];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while alive(api) {
        assert!(tokio::time::Instant::now() < deadline, "{}", a.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    a.exit().await;
    seen.client.shutdown_async().await;
}

/// One worker cannot be handed over, so the second copy waits for the first to stop, and then
/// goes on without it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_goes_on_once_the_running_copy_it_waits_for_is_stopped() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-waits";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    // Another supervisor is replacing `web`.
    let open = json!({
        "action": "open", "name": "web", "namespace": namespace, "replacement": "x",
        "timeout_ms": 600_000,
    });
    call_in(port, None, "engine::workers::handover", open)
        .await
        .unwrap();
    let metadata = iii_sdk::iii::WorkerMetadata {
        name: "web".into(),
        namespace: Some(namespace.into()),
        isolation: Some("handover:x".into()),
        ..Default::default()
    };
    let other = register_worker(
        &format!("ws://127.0.0.1:{port}"),
        InitOptions {
            metadata: Some(metadata),
            namespace: Some(namespace.into()),
            ..Default::default()
        },
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    says(&b, "waiting for the worker that holds its name to stop").await;
    other.shutdown_async().await;
    a.stop().await;
    seen.wait_for(&b).await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// The process compose started for a worker it took over dies, and the one that registered
/// lives on: that is no other copy having taken the worker.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_taken_over_is_still_supervised_when_its_parent_dies() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-parent";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start_failing(port, namespace, "a", &[], "background", true);
    seen.wait_for(&a).await;
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_failing(port, namespace, "b", &flags, "background", true);
    seen.wait_for(&b).await;
    a.stop().await;
    let worker = b.starts("api")[0];
    let parent = std::process::Command::new("ps")
        .args(["-o", "ppid=", "-p", &worker.to_string()])
        .output()
        .unwrap();
    let parent: i32 = String::from_utf8(parent.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_ne!(Some(parent as u32), b.daemon.id());
    kill9(parent);
    tokio::time::sleep(Duration::from_secs(5)).await;
    if b.starts("api").len() == 1 {
        kill9(worker);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while b.starts("api").len() == 1 {
        assert!(tokio::time::Instant::now() < deadline, "{}", b.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    seen.wait_for(&b).await;
    let _ = b.daemon.kill().await;
    seen.client.shutdown_async().await;
}

/// With nobody to take over it was a plain `--up`: refused its name later, it exits.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_of_nothing_ends_when_another_daemon_takes_its_name() {
    isolate_state();
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let namespace = "take-over-nothing";
    let seen = Observed::new(port, namespace);
    let mut b = ProjectCopy::start(through.port, namespace, "b", &["--take-over"]);
    seen.wait_for(&b).await;
    through.point_at(9);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let other = [("other", "other")];
    let mut c = ProjectCopy::start_with(port, namespace, "c", &[], "", true, &other);
    answer(&seen, &["other"], "c", &|| c.log()).await;
    through.point_at(port);
    b.exit().await;
    c.stop().await;
    seen.client.shutdown_async().await;
}

/// A null from `--config-function` is no value: written, it would take the running copy's away.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_writes_no_null_configuration() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-null";
    let seen = Observed::new(port, namespace);
    seen.client.register_function(
        "host::config",
        RegisterFunction::new(|_: Value| Ok::<_, iii_sdk::Error>(json!({ "value": null }))),
    );
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let flags = ["--take-over", "--config-function", "host::config"];
    let mut b = ProjectCopy::start(port, namespace, "b", &flags);
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(b.log().contains("CONFIG_FETCH_FAILED"), "{}", b.log());
    assert_eq!(seen.configuration("api").await, json!({ "copy": "a" }));
    seen.answered_by(&a).await.expect("the running copy");
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// The engine goes away for good while the second copy prepares: that copy stops in a moment
/// and says which configuration may be left.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_ends_soon_when_the_engine_does_not_come_back() {
    isolate_state();
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let namespace = "take-over-gone";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_failing(through.port, namespace, "b", &flags, "slow:web", true);
    started(&b, "web").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    through.point_at(9);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let told = std::time::Instant::now();
    terminate(&b);
    b.exit().await;
    let took = told.elapsed();
    assert!(took < Duration::from_secs(20), "{took:?}: {}", b.log());
    assert!(
        b.log().contains("the engine does not answer"),
        "{}",
        b.log()
    );
    seen.answered_by(&a).await.expect("the running copy");
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// `compose` itself moves last, once the first copy has answered its calls: told to stop
/// meanwhile, the second copy does.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_can_be_stopped_while_the_first_daemon_answers_its_calls() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-stop";
    let seen = Arc::new(Observed::new(port, namespace));
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let logs = seen.call("compose::logs", json!({ "tail": 1 })).await;
    let cursors: serde_json::Map<String, Value> = logs.unwrap()["containers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|it| {
            let name = it["container"].as_str().unwrap().to_string();
            (name, it["cursor"].clone())
        })
        .collect();
    let held = tokio::spawn({
        let seen = seen.clone();
        let wait = json!({ "cursors": cursors, "wait_ms": 30_000 });
        async move { seen.call("compose::logs", wait).await }
    });
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    answer(&seen, &["api", "web"], "b", &|| b.log()).await;
    let told = std::time::Instant::now();
    terminate(&b);
    b.exit().await;
    let took = told.elapsed();
    assert!(took < Duration::from_secs(6), "{took:?}: {}", b.log());
    held.abort();
    let _ = a.daemon.kill().await;
}

/// `web` is renamed, and the running copy is away as the second one looks: it is waited for, and
/// one that has really left is remembered. Either way nothing moves and `web::who` has a worker.
#[cfg(unix)]
async fn a_renamed_worker_is_noticed(namespace: &str, stops: bool) {
    isolate_state();
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(through.port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let containers = [("site", "web"), ("api", "api")];
    let flags = ["--take-over"];
    let mut b =
        ProjectCopy::start_with(port, namespace, "b", &flags, "slow:api", true, &containers);
    started(&b, "api").await;
    if stops {
        a.stop().await;
    } else {
        tokio::time::sleep(Duration::from_secs(7)).await;
        through.point_at(9);
        tokio::time::sleep(Duration::from_secs(3)).await;
        through.point_at(port);
    }
    assert!(!b.exit().await.success(), "{}", b.log());
    assert!(b.log().contains("FUNCTION_CHANGES_WORKER"), "{}", b.log());
    if !stops {
        seen.wait_for(&a).await;
        a.stop().await;
    }
    seen.client.shutdown_async().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_waits_for_a_running_copy_that_is_away_to_compare() {
    a_renamed_worker_is_noticed("take-over-away", false).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_compares_with_a_running_copy_that_stopped() {
    a_renamed_worker_is_noticed("take-over-left", true).await;
}

/// The daemon also lists a copy of the project it stopped: the one that runs is taken over.
/// `prefix` puts its directory before or after the other's.
#[cfg(unix)]
async fn the_copy_that_runs_is_taken_over(prefix: &str, namespace: &str) {
    isolate_state();
    let port = spawn_engine().await;
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let old = a.dir.path().join("worker-compose.yaml");
    let dir = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
    let both = [("api", "api"), ("web", "web")];
    let new = ProjectCopy::write(dir.path(), namespace, "n", "", true, &both);
    // Served a moment after the workers are.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while let Err(error) = seen.call("compose::down", json!({ "file": old })).await {
        assert!(tokio::time::Instant::now() < deadline, "{error}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    seen.call("compose::up", json!({ "file": new }))
        .await
        .unwrap();
    answer(&seen, &["api", "web"], "n", &|| a.log()).await;
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    seen.wait_for(&b).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    for key in ["api", "web"] {
        let starts = std::fs::read_to_string(dir.path().join("workers").join(key).join("starts"));
        let pid = starts.unwrap().lines().next().unwrap().parse().unwrap();
        while alive(pid) {
            let logs = format!("{key} still runs\n--- a\n{}\n--- b\n{}", a.log(), b.log());
            assert!(tokio::time::Instant::now() < deadline, "{logs}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_ignores_a_stopped_copy_listed_after_the_one_that_runs() {
    the_copy_that_runs_is_taken_over("+a", "take-over-two-first").await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_ignores_a_stopped_copy_listed_before_the_one_that_runs() {
    the_copy_that_runs_is_taken_over("zz", "take-over-two-last").await;
}

/// The second copy is cut off for some seconds while it prepares: what it wrote is put back.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_puts_the_configuration_back_after_an_outage() {
    isolate_state();
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let namespace = "take-over-outage";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_failing(through.port, namespace, "b", &flags, "slow:web", true);
    started(&b, "web").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(seen.configuration("api").await, json!({ "copy": "b" }));
    through.point_at(9);
    tokio::time::sleep(Duration::from_secs(8)).await;
    through.point_at(port);
    assert!(!b.exit().await.success(), "{}", b.log());
    assert_eq!(
        seen.configuration("api").await,
        json!({ "copy": "a" }),
        "{}",
        b.log()
    );
    a.stop().await;
    seen.client.shutdown_async().await;
}

/// The running copy stops while the second one prepares, so that one took nothing over: refused
/// its name later, it exits.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_took_nothing_over_ends_when_another_daemon_takes_its_name() {
    isolate_state();
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let namespace = "take-over-stopped";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_failing(through.port, namespace, "b", &flags, "slow:api", true);
    started(&b, "api").await;
    a.stop().await;
    seen.wait_for(&b).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    through.point_at(9);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let other = [("other", "other")];
    let mut c = ProjectCopy::start_with(port, namespace, "c", &[], "", true, &other);
    answer(&seen, &["other"], "c", &|| c.log()).await;
    through.point_at(port);
    b.exit().await;
    c.stop().await;
    seen.client.shutdown_async().await;
}

/// A daemon that took over asks nobody about a later `compose::up`.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_up_after_a_take_over_does_not_wait() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-later-up";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let mut b = ProjectCopy::start(port, namespace, "b", &["--take-over"]);
    seen.wait_for(&b).await;
    a.stop().await;
    let file = b.dir.path().join("worker-compose.yaml");
    let began = std::time::Instant::now();
    let up = seen.call("compose::up", json!({ "file": file })).await;
    assert_eq!(up.unwrap()["status"], "ok", "{}", b.log());
    assert!(began.elapsed() < Duration::from_secs(4), "{}", b.log());
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// A `start-first` restart hands a name from a worker of the daemon to another of its own: it
/// took nothing over, and refused its name later, it exits.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_start_first_restart_is_no_take_over() {
    isolate_state();
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let namespace = "start-first-refused";
    let seen = Observed::new(port, namespace);
    let dir = tempfile::tempdir().unwrap();
    let both = [("api", "api"), ("web", "web")];
    let file = ProjectCopy::write(dir.path(), namespace, "a", "", true, &both);
    let text = std::fs::read_to_string(&file).unwrap();
    let attempts = "      max_attempts: 1\n";
    let start_first = format!("{attempts}      order: start-first\n");
    std::fs::write(&file, text.replace(attempts, &start_first)).unwrap();
    let mut a = ProjectCopy::start_file(through.port, "a", &[], dir, &file);
    seen.wait_for(&a).await;
    let restart = json!({ "file": file, "worker": "api" });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while let Err(error) = seen.call("compose::restart", restart.clone()).await {
        assert!(tokio::time::Instant::now() < deadline, "{error}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(a.starts("api").len(), 2, "{}", a.log());
    through.point_at(9);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let other = [("other", "other")];
    let mut c = ProjectCopy::start_with(port, namespace, "c", &[], "", true, &other);
    answer(&seen, &["other"], "c", &|| c.log()).await;
    through.point_at(port);
    a.exit().await;
    c.stop().await;
    seen.client.shutdown_async().await;
}

/// The running copy, told to stop as the second one compares, takes its workers' time to do it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_goes_on_after_a_running_copy_that_stops_slowly() {
    isolate_state();
    let port = spawn_engine().await;
    let namespace = "take-over-slow-stop";
    let seen = Observed::new(port, namespace);
    let dir = tempfile::tempdir().unwrap();
    let both = [("api", "api"), ("web", "web")];
    let file = ProjectCopy::write(dir.path(), namespace, "a", "", true, &both);
    let text = std::fs::read_to_string(&file).unwrap();
    let (first, last) = text.rsplit_once("run: \"'").unwrap();
    std::fs::write(&file, format!("{first}run: \"trap '' TERM; '{last}")).unwrap();
    let mut a = ProjectCopy::start_file(port, "a", &[], dir, &file);
    seen.wait_for(&a).await;
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_failing(port, namespace, "b", &flags, "slow:web", true);
    started(&b, "web").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    a.stop().await;
    seen.wait_for(&b).await;
    b.stop().await;
    seen.client.shutdown_async().await;
}

/// The daemon of the running copy has two projects and is away as the second copy begins to
/// compare: it is still told which of them to stop the replaced workers of.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn take_over_stops_what_it_replaced_after_the_running_copy_was_away() {
    isolate_state();
    let port = spawn_engine().await;
    let through = Proxy::to(port).await;
    let namespace = "take-over-away-two";
    let seen = Observed::new(port, namespace);
    let mut a = ProjectCopy::start(through.port, namespace, "a", &[]);
    seen.wait_for(&a).await;
    let dir = tempfile::tempdir().unwrap();
    let file = ProjectCopy::write(dir.path(), namespace, "x", "", true, &[("x", "x")]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while let Err(error) = seen.call("compose::up", json!({ "file": file })).await {
        assert!(tokio::time::Instant::now() < deadline, "{error}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let flags = ["--take-over"];
    let mut b = ProjectCopy::start_failing(port, namespace, "b", &flags, "slow:web", true);
    started(&b, "web").await;
    tokio::time::sleep(Duration::from_secs(7)).await;
    through.point_at(9);
    tokio::time::sleep(Duration::from_secs(3)).await;
    through.point_at(port);
    answer(&seen, &["api", "web"], "b", &|| b.log()).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while ["api", "web"].iter().any(|key| alive(a.starts(key)[0])) {
        let logs = format!("--- a\n{}\n--- b\n{}", a.log(), b.log());
        assert!(tokio::time::Instant::now() < deadline, "{logs}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    a.stop().await;
    b.stop().await;
    seen.client.shutdown_async().await;
}
