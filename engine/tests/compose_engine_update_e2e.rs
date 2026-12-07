//! `compose::engine-update` end to end: a daemon on one build of iii replaces itself with another
//! served by a local release server, then either keeps it or rolls back.
//!
//! One debug build plays both releases: each copy has its version written into the slot that
//! debug builds carry (`iii::version`), so the copy it starts from says 0.28.0 and the one it
//! installs says 0.28.1. Linux only: the slot is patched in an ELF file, and the daemon's
//! restart is an `exec` of the binary it swapped in place.
#![cfg(target_os = "linux")]

use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

use iii_sdk::{InitOptions, protocol::CallRequest, register_worker};
use serde_json::{Value, json};

const OLD: &str = "0.28.0";
const NEW: &str = "0.28.1";
/// Ports these tests must never take, even when free: the user's engine and its neighbours.
const NEVER: &[u16] = &[49134, 3111, 3112, 3113, 49244, 49470];

/// A free local port that is none of [`NEVER`].
fn free_listener() -> TcpListener {
    loop {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        if !NEVER.contains(&listener.local_addr().unwrap().port()) {
            return listener;
        }
    }
}

fn free_port() -> u16 {
    free_listener().local_addr().unwrap().port()
}

/// The target triple `iii update` names its archive for on this machine.
fn release_target() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "x86_64-unknown-linux-musl"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-gnu"
    } else {
        panic!("no iii release target for this architecture")
    }
}

fn archive_name() -> String {
    format!("iii-{}.tar.gz", release_target())
}

fn checksum_name() -> String {
    format!("iii-{}.sha256", release_target())
}

/// The two builds, made once per test binary: stripped copies of the debug build, each with its
/// version written into the slot.
struct Builds {
    old: PathBuf,
    new: PathBuf,
}

fn builds() -> &'static Builds {
    static BUILDS: OnceLock<Builds> = OnceLock::new();
    BUILDS.get_or_init(|| {
        // Kept between runs, and made again when the debug build changes.
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("engine-update-builds");
        std::fs::create_dir_all(&dir).unwrap();
        let source = std::fs::metadata(env!("CARGO_BIN_EXE_iii")).unwrap();
        let stamp = format!("{} {:?}", source.len(), source.modified().unwrap());
        let builds = Builds {
            old: dir.join("iii-old"),
            new: dir.join("iii-new"),
        };
        let stamp_path = dir.join("stamp");
        if std::fs::read_to_string(&stamp_path).ok().as_deref() != Some(stamp.as_str())
            || !builds.old.exists()
            || !builds.new.exists()
        {
            versioned_copy(&builds.old, OLD);
            versioned_copy(&builds.new, NEW);
            std::fs::write(&stamp_path, stamp).unwrap();
        }
        builds
    })
}

/// A copy of the debug build that reports `version`. Stripped of its debug info first, which
/// leaves the slot and makes every copy the update takes much smaller.
fn versioned_copy(path: &Path, version: &str) {
    // Written beside it and renamed: a run that stops half way leaves no half binary.
    let staged = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::copy(env!("CARGO_BIN_EXE_iii"), &staged).unwrap();
    let _ = Command::new("strip")
        .arg("--strip-debug")
        .arg(&staged)
        .status();
    let mut bytes = std::fs::read(&staged).unwrap();
    const MARKER: &[u8] = b"III-TEST-ENGINE-VERSION-SLOT:";
    const SLOT: usize = 96;
    let value = SLOT - MARKER.len();
    let at = bytes
        .windows(MARKER.len())
        .enumerate()
        .filter(|(_, window)| *window == MARKER)
        .map(|(at, _)| at + MARKER.len())
        .find(|start| {
            bytes
                .get(*start..*start + value)
                .is_some_and(|slot| slot.iter().all(|byte| *byte == 0))
        })
        .expect("a debug build carries an empty version slot");
    bytes[at..at + version.len()].copy_from_slice(version.as_bytes());
    std::fs::write(&staged, bytes).unwrap();
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
    let says = Command::new(&staged).arg("--version").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&says.stdout).trim(), version);
    std::fs::rename(&staged, path).unwrap();
}

/// Serves `/repos/iii-hq/iii/releases/...` and the assets of one release, as GitHub does.
fn serve_release(dir: PathBuf, version: &str) -> u16 {
    let listener = free_listener();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let assets = [archive_name(), checksum_name()]
        .into_iter()
        .map(|name| {
            json!({
                "name": name,
                "browser_download_url": format!("{base}/assets/{name}"),
                "size": std::fs::metadata(dir.join(&name)).unwrap().len(),
            })
        })
        .collect::<Vec<_>>();
    let release = json!({
        "tag_name": format!("iii/v{version}"),
        "prerelease": false,
        "html_url": format!("{base}/releases/tag/iii/v{version}"),
        "assets": assets,
    })
    .to_string();
    let named = format!("/repos/iii-hq/iii/releases/tags/iii/v{version}");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (dir, release, named) = (dir.clone(), release.clone(), named.clone());
            std::thread::spawn(move || answer(stream, &dir, &release, &named));
        }
    });
    port
}

fn answer(stream: TcpStream, dir: &Path, release: &str, named: &str) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request = String::new();
    if reader.read_line(&mut request).is_err() {
        return;
    }
    loop {
        let mut header = String::new();
        match reader.read_line(&mut header) {
            Ok(0) | Err(_) => break,
            Ok(_) if header == "\r\n" => break,
            Ok(_) => {}
        }
    }
    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut stream = stream;
    let send = |stream: &mut TcpStream, status: &str, kind: &str, length: u64| {
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
        )
    };
    if path == "/repos/iii-hq/iii/releases/latest" || path == named {
        let _ = send(
            &mut stream,
            "200 OK",
            "application/json",
            release.len() as u64,
        );
        let _ = stream.write_all(release.as_bytes());
    } else if let Some(name) = path.strip_prefix("/assets/")
        && let Ok(mut file) = std::fs::File::open(dir.join(name))
    {
        let length = file.metadata().unwrap().len();
        let _ = send(&mut stream, "200 OK", "application/octet-stream", length);
        let _ = std::io::copy(&mut file, &mut stream);
    } else {
        let _ = send(&mut stream, "404 Not Found", "text/plain", 0);
    }
}

/// The archive and checksum of a release whose `iii` is `binary`.
fn pack_release(dir: &Path, binary: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let archive = dir.join(archive_name());
    let file = std::fs::File::create(&archive).unwrap();
    // Stored, not compressed: the test checks the path, not gzip.
    let gzip = flate2::write::GzEncoder::new(file, flate2::Compression::none());
    let mut tar = tar::Builder::new(gzip);
    tar.append_path_with_name(binary, "iii").unwrap();
    tar.into_inner().unwrap().finish().unwrap();
    let sum = Command::new("sha256sum").arg(&archive).output().unwrap();
    assert!(sum.status.success(), "sha256sum failed");
    let hash = String::from_utf8_lossy(&sum.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    std::fs::write(
        dir.join(checksum_name()),
        format!("{hash}  {}\n", archive_name()),
    )
    .unwrap();
}

/// One project on the old build, with a release server offering the new one.
struct Case {
    root: tempfile::TempDir,
    namespace: String,
    port: u16,
    release_port: u16,
    daemon: Option<Child>,
}

impl Case {
    /// `release` is the `iii` the release server offers.
    fn new(name: &str, release: &Path) -> Self {
        let root = tempfile::Builder::new()
            .prefix(&format!("engine-update-{name}-"))
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::copy(&builds().old, bin.join("iii")).unwrap();
        pack_release(&root.path().join("release"), release);
        let release_port = serve_release(root.path().join("release"), NEW);
        let port = free_port();
        let namespace = format!("eu-{name}");
        let project = root.path().join("project");
        std::fs::create_dir_all(project.join("home")).unwrap();
        let worker = project.join("api.sh");
        std::fs::write(
            &worker,
            format!(
                "#!/bin/sh\nEXE='{exe}'\nFAIL_ON='{fail}'\nif [ -f \"$FAIL_ON\" ] && [ \"$(\"$EXE\" --version)\" = \"$(cat \"$FAIL_ON\")\" ]; then\n  echo \"api: refusing to run on iii $(cat \"$FAIL_ON\")\" >&2\n  exit 1\nfi\nexec '{test}' --ignored --exact engine_update_worker_fixture --nocapture\n",
                exe = bin.join("iii").display(),
                fail = root.path().join("fail-on").display(),
                test = std::env::current_exe().unwrap().display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            project.join("worker-compose.yaml"),
            format!(
                "namespace: {namespace}\nstartup_timeout: 60s\nstop_timeout: 5s\nengine:\n  url: ws://127.0.0.1:{port}\n  workers:\n    iii-worker-manager:\n      host: 127.0.0.1\n      port: {port}\ncontainers:\n  api:\n    worker: path://.\n    scripts:\n      run: ./api.sh\n"
            ),
        )
        .unwrap();
        Self {
            root,
            namespace,
            port,
            release_port,
            daemon: None,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn compose_file(&self) -> PathBuf {
        self.path("project/worker-compose.yaml")
            .canonicalize()
            .unwrap()
    }

    fn record_path(&self) -> PathBuf {
        self.path("state")
            .join(iii_compose::state::project_slug(&self.compose_file()))
            .join("engine-update.json")
    }

    fn record(&self) -> Option<Value> {
        let text = std::fs::read(self.record_path()).ok()?;
        serde_json::from_slice(&text).ok()
    }

    /// Starts the daemon on the old build, its output in files as a `nohup` run's would be.
    fn start(&mut self) {
        let out = std::fs::File::create(self.path("daemon.out")).unwrap();
        let err = std::fs::File::create(self.path("daemon.err")).unwrap();
        let child = Command::new(self.path("bin/iii"))
            .current_dir(self.path("project"))
            .args(["compose", "--namespace", &self.namespace, "--up"])
            .env("HOME", self.path("project/home"))
            .env("III_COMPOSE_STATE_DIR", self.path("state"))
            .env(
                "III_RELEASE_API_URL",
                format!("http://127.0.0.1:{}", self.release_port),
            )
            .env("III_TELEMETRY_ENABLED", "false")
            .env("NO_COLOR", "1")
            // Not under a supervisor here, whatever runs the tests.
            .env_remove("INVOCATION_ID")
            .env_remove("XPC_SERVICE_NAME")
            .env_remove("III_URL")
            .env_remove("III_COMPOSE_NAMESPACE")
            .env_remove("III_GITHUB_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .spawn()
            .unwrap();
        self.daemon = Some(child);
    }

    fn output(&self) -> String {
        let read = |name| std::fs::read_to_string(self.path(name)).unwrap_or_default();
        format!(
            "--- daemon.out\n{}\n--- daemon.err\n{}\n--- guard.log\n{}",
            read("daemon.out"),
            read("daemon.err"),
            std::fs::read_to_string(self.record_path().with_file_name("engine-update-guard.log"))
                .unwrap_or_default()
        )
    }

    /// A `compose::*` call to this daemon. Errors while the engine restarts are the caller's.
    async fn call(&self, function: &str, payload: Value) -> Result<Value, String> {
        let client = register_worker(
            &format!("ws://127.0.0.1:{}", self.port),
            InitOptions {
                metadata: Some(iii_sdk::iii::WorkerMetadata {
                    name: format!("engine-update-test-{}", uuid::Uuid::new_v4()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let request = CallRequest {
            function_id: function.to_string(),
            payload,
            action: None,
            timeout_ms: Some(30_000),
        };
        let result = tokio::time::timeout(
            Duration::from_secs(40),
            client.call(request.namespace(&self.namespace)),
        )
        .await;
        client.shutdown_async().await;
        match result {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(_) => Err("timed out".to_string()),
        }
    }

    /// [`Self::call`], once the daemon registered `function`: mutations come after its startup.
    async fn call_registered(&self, function: &str, payload: Value) -> Result<Value, String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match self.call(function, payload.clone()).await {
                Err(error) if error.contains("not found") && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                answer => return answer,
            }
        }
    }

    /// Waits for `api` to run, as `compose::status` says.
    async fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            self.reap();
            if let Ok(status) = self.call("compose::status", json!({})).await
                && api_state(&status).as_deref() == Some("ready")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("api never became ready\n{}", self.output());
    }

    /// Polls the operation until it ends, through the restart.
    async fn wait_finished(&mut self, operation_id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(300);
        while Instant::now() < deadline {
            self.reap();
            if let Ok(snapshot) = self
                .call(
                    "compose::operation",
                    json!({ "operation_id": operation_id }),
                )
                .await
                && snapshot["status"] != "running"
            {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("the update never finished\n{}", self.output());
    }

    /// Waits for the original daemon process when it exited, so it is no zombie.
    fn reap(&mut self) {
        if let Some(daemon) = &mut self.daemon {
            let _ = daemon.try_wait();
        }
    }

    fn daemon_pid(&self) -> u32 {
        self.daemon.as_ref().unwrap().id()
    }

    fn exe_version(&self) -> String {
        let says = Command::new(self.path("bin/iii"))
            .arg("--version")
            .env("III_TELEMETRY_ENABLED", "false")
            .output()
            .unwrap();
        String::from_utf8_lossy(&says.stdout).trim().to_string()
    }
}

impl Drop for Case {
    /// Stops whichever daemon runs the project now: the one the test started, or the one the
    /// guard started.
    fn drop(&mut self) {
        let mut pids = Vec::new();
        if let Some(daemon) = &mut self.daemon
            && daemon.try_wait().ok().flatten().is_none()
        {
            pids.push(daemon.id());
        }
        if let Some(pid) = self.record().and_then(|record| record["pid"].as_u64()) {
            pids.push(pid as u32);
        }
        pids.dedup();
        for pid in &pids {
            if running(*pid) && is_ours(*pid, self.root.path()) {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(*pid as i32),
                    nix::sys::signal::Signal::SIGTERM,
                );
            }
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while pids.iter().any(|pid| running(*pid)) && Instant::now() < deadline {
            self.reap();
            std::thread::sleep(Duration::from_millis(100));
        }
        for pid in &pids {
            if running(*pid) && is_ours(*pid, self.root.path()) {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(*pid as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
        if let Some(daemon) = &mut self.daemon {
            let _ = daemon.wait();
        }
    }
}

fn running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .and_then(|(_, rest)| rest.trim_start().chars().next())
            .is_some_and(|state| !matches!(state, 'Z' | 'X'))
    })
}

/// Whether `pid` runs a binary under this case's directory: never signal anything else.
fn is_ours(pid: u32, root: &Path) -> bool {
    // A binary replaced since it started reads `<path> (deleted)`, still under the directory.
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| exe.starts_with(root))
}

fn api_state(status: &Value) -> Option<String> {
    let containers = status
        .get("containers")
        .or_else(|| status.get("projects"))
        .and_then(Value::as_array)?;
    containers
        .iter()
        .find(|container| container["container"] == "api")
        .and_then(|container| container["state"].as_str())
        .map(str::to_string)
}

/// The worker `api.sh` runs: connects as compose named it, and stays.
#[test]
#[ignore]
fn engine_update_worker_fixture() {
    let client = iii_sdk::register_worker_from_env(InitOptions::default());
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if matches!(
            client.get_connection_state(),
            iii_sdk::runtime::IIIConnectionState::Connected
        ) {
            loop {
                std::thread::park_timeout(Duration::from_secs(1));
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("fixture worker never connected");
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn an_update_restarts_on_the_new_build_and_keeps_it() {
    let mut case = Case::new("keeps", &builds().new);
    case.start();
    case.wait_ready().await;
    let pid = case.daemon_pid();
    let compose_before = std::fs::read(case.compose_file()).unwrap();

    let check = case
        .call("compose::engine-check", json!({}))
        .await
        .unwrap_or_else(|error| panic!("engine-check: {error}\n{}", case.output()));
    assert_eq!(check["current"], OLD, "{check}");
    assert_eq!(check["target"], NEW, "{check}");
    assert_eq!(check["up_to_date"], false, "{check}");
    assert_eq!(check["can_update"], true, "{check}");
    assert_eq!(check["reason"], Value::Null, "{check}");
    assert_eq!(check["managed"], true, "{check}");
    assert_eq!(
        check["manual_command"],
        Value::Null,
        "a custom path has none: {check}"
    );
    assert_eq!(
        check["exe_path"],
        case.path("bin/iii")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .as_ref(),
        "{check}"
    );
    assert_eq!(check["workers"][0]["key"], "api", "{check}");
    assert_eq!(check["workers"][0]["status"], "unknown", "{check}");

    let operation_id = format!("compose:engine-update-{}", uuid::Uuid::new_v4());
    let accepted = case
        .call_registered(
            "compose::engine-update",
            json!({ "version": NEW, "operation_id": operation_id }),
        )
        .await
        .unwrap_or_else(|error| panic!("engine-update: {error}\n{}", case.output()));
    assert_eq!(accepted["status"], "accepted", "{accepted}");

    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(
        snapshot["status"],
        "succeeded",
        "{snapshot}\n{}",
        case.output()
    );
    assert_eq!(
        snapshot["results"],
        json!({ "engine": { "from": OLD, "to": NEW }, "workers": [] }),
        "{snapshot}"
    );
    assert!(
        snapshot["last_sequence"].as_u64().unwrap() > 5,
        "the new daemon carried the sequence on: {snapshot}"
    );
    assert_eq!(case.exe_version(), NEW);
    assert!(running(pid), "the daemon keeps its pid across the restart");
    assert!(
        case.daemon.as_mut().unwrap().try_wait().unwrap().is_none(),
        "the daemon the test started still runs, now as iii {NEW}\n{}",
        case.output()
    );
    case.wait_ready().await;
    assert_eq!(std::fs::read(case.compose_file()).unwrap(), compose_before);
    let record = case.record().expect("the record answers for a day");
    assert_eq!(record["phase"], "complete", "{record}");
    assert_eq!(record["verify"], json!(["api"]), "{record}");
    assert_eq!(record["before"]["api"], "ready", "{record}");
    assert_eq!(record["attempts"], 1, "{record}");
    assert!(
        !case.record_path().with_file_name("engine-update").exists(),
        "the saved binary and files go once the update stays"
    );

    // Done is done: a second update to the same release is refused.
    let again = case
        .call_registered("compose::engine-update", json!({ "version": NEW }))
        .await
        .unwrap_err();
    assert!(again.contains("ENGINE_UP_TO_DATE"), "{again}");
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_worker_that_fails_on_the_new_build_rolls_the_update_back() {
    let mut case = Case::new("rolls", &builds().new);
    // `api` refuses to run on the new build only.
    std::fs::write(case.path("fail-on"), NEW).unwrap();
    case.start();
    case.wait_ready().await;
    let pid = case.daemon_pid();
    let compose_before = std::fs::read(case.compose_file()).unwrap();

    let operation_id = format!("compose:engine-update-{}", uuid::Uuid::new_v4());
    case.call_registered(
        "compose::engine-update",
        json!({ "version": NEW, "operation_id": operation_id }),
    )
    .await
    .unwrap_or_else(|error| panic!("engine-update: {error}\n{}", case.output()));

    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(
        snapshot["status"],
        "failed",
        "{snapshot}\n{}",
        case.output()
    );
    let detail = snapshot["last_event"]["detail"].as_str().unwrap();
    assert_eq!(
        detail,
        format!("rolled back to {OLD}: api failed on iii {NEW}"),
        "{snapshot}"
    );
    assert_eq!(
        snapshot["results"],
        json!({ "engine": { "from": OLD, "to": NEW }, "workers": [] }),
        "{snapshot}"
    );
    assert_eq!(case.exe_version(), OLD, "the old build is back");
    assert!(
        running(pid),
        "the daemon keeps its pid across both restarts"
    );
    case.wait_ready().await;
    assert_eq!(std::fs::read(case.compose_file()).unwrap(), compose_before);
    let record = case.record().unwrap();
    assert_eq!(record["phase"], "failed", "{record}");
    assert_eq!(record["rollback_announced"], true, "{record}");

    // The daemon takes changes again.
    let accepted = case.call("compose::engine-check", json!({})).await.unwrap();
    assert_eq!(accepted["current"], OLD, "{accepted}");
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_new_build_that_dies_before_it_reads_the_record_is_rolled_back_by_the_guard() {
    // It answers `--version` as the release, so the update installs it, and dies on anything
    // else: nothing of the new binary ever runs.
    let scratch = tempfile::Builder::new()
        .prefix("engine-update-broken-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let broken = scratch.path().join("iii");
    std::fs::write(
        &broken,
        format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo {NEW}; exit 0; fi\nexit 1\n"),
    )
    .unwrap();
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut case = Case::new("guard", &broken);
    case.start();
    case.wait_ready().await;
    let pid = case.daemon_pid();
    let compose_before = std::fs::read(case.compose_file()).unwrap();

    let operation_id = format!("compose:engine-update-{}", uuid::Uuid::new_v4());
    case.call_registered(
        "compose::engine-update",
        json!({ "version": NEW, "operation_id": operation_id }),
    )
    .await
    .unwrap_or_else(|error| panic!("engine-update: {error}\n{}", case.output()));

    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(
        snapshot["status"],
        "failed",
        "{snapshot}\n{}",
        case.output()
    );
    assert_eq!(
        snapshot["last_event"]["detail"],
        format!("rolled back to {OLD}: iii {NEW} stopped before its workers were verified"),
        "{snapshot}"
    );
    let status = case.daemon.as_mut().unwrap().wait().unwrap();
    assert_eq!(
        status.code(),
        Some(1),
        "the broken build ran in the daemon's place"
    );
    let record = case.record().unwrap();
    let restarted = record["pid"].as_u64().unwrap() as u32;
    assert_ne!(restarted, pid, "the guard started the old daemon itself");
    assert!(running(restarted));
    let guard =
        std::fs::read_to_string(case.record_path().with_file_name("engine-update-guard.log"))
            .unwrap();
    assert!(
        guard.contains(&format!(
            "rolling back: iii {NEW} stopped before its workers were verified"
        )),
        "{guard}"
    );
    assert!(
        guard.contains(&format!("started iii {OLD} again")),
        "{guard}"
    );
    assert_eq!(case.exe_version(), OLD, "the old build is back");
    case.wait_ready().await;
    assert_eq!(std::fs::read(case.compose_file()).unwrap(), compose_before);
}
