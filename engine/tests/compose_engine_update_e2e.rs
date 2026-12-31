//! `compose::engine-update` end to end: a daemon on one build of iii replaces itself with another
//! served by a local release server, then either keeps it or rolls back.
//!
//! One debug build plays both releases: each copy has its version written into the slot that
//! debug builds carry (`iii::version`), so the copy it starts from says 0.28.0 and the one it
//! installs says 0.28.1. Linux and debug builds only: the slot is patched in an ELF file, the
//! daemon's restart is an `exec` of the binary it swapped in place, and the release server and
//! the switches that make a build hang or crash on purpose exist in debug builds alone.
//!
//! Each project's compose file is a symlink to the real one, beside a lock, so every test also
//! checks that an update writes through the link and keeps the files' modes.
#![cfg(all(target_os = "linux", debug_assertions))]

use std::{
    hash::{Hash, Hasher},
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

use iii_sdk::{
    Capture, IIIClient, InitOptions, ObserverHandle, RegisterFunction, Source,
    protocol::CallRequest, register_worker,
};
use serde_json::{Value, json};

const OLD: &str = "0.28.0";
const NEW: &str = "0.28.1";
/// Ports these tests must never take, even when free: the user's engine and its neighbours.
const NEVER: &[u16] = &[49134, 49190, 3111, 3112, 3113, 49244, 49470];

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

/// Serves `/download/iii` and the archive of one release, as the iii registry does.
fn serve_release(dir: PathBuf, version: &str) -> u16 {
    let listener = free_listener();
    let port = listener.local_addr().unwrap().port();
    let release = json!({
        "name": "iii",
        "type": "executable",
        "version": version,
        "config": null,
        "binaries": {
            release_target(): {
                "url": format!("http://127.0.0.1:{port}/assets/{}", archive_name()),
                "sha256": sha256(&dir.join(archive_name())),
            },
        },
    })
    .to_string();
    let named = format!("/download/iii?version={version}");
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
    // While `hold` exists beside the assets, a download waits: the update stays in it.
    if path.starts_with("/assets/") {
        let deadline = Instant::now() + Duration::from_secs(30);
        while dir.join("hold").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let mut stream = stream;
    let send = |stream: &mut TcpStream, status: &str, kind: &str, length: u64| {
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
        )
    };
    if path == "/download/iii?version=latest" || path == named {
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

/// The archive of a release whose `iii` is `binary`.
fn pack_release(dir: &Path, binary: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let archive = dir.join(archive_name());
    let file = std::fs::File::create(&archive).unwrap();
    // Stored, not compressed: the test checks the path, not gzip.
    let gzip = flate2::write::GzEncoder::new(file, flate2::Compression::none());
    let mut tar = tar::Builder::new(gzip);
    tar.append_path_with_name(binary, "iii").unwrap();
    tar.into_inner().unwrap().finish().unwrap();
}

fn sha256(path: &Path) -> String {
    let sum = Command::new("sha256sum").arg(path).output().unwrap();
    assert!(sum.status.success(), "sha256sum failed");
    String::from_utf8_lossy(&sum.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

/// One project on the old build, with a release server offering the new one.
struct Case {
    root: tempfile::TempDir,
    namespace: String,
    port: u16,
    release_port: u16,
    daemon: Option<Child>,
    /// More variables for every start: the debug switches a test sets.
    env: Vec<(&'static str, String)>,
}

/// The files an update replaces and a rollback puts back, as they are now.
#[derive(Debug, PartialEq, Eq)]
struct Files {
    /// A hash of `bin/iii`: the binaries are too large to print.
    binary: u64,
    compose: String,
    compose_mode: u32,
    lock: String,
    lock_mode: u32,
    /// `worker-compose.yaml` is still a symlink to the real file.
    linked: bool,
}

fn hash_of(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// What the debug-only `III_TEST_ENGINE_UPDATE_EDIT=1` appends to the compose file and its lock
/// during an update, where a worker that moves would write them.
const EDITED: &str = "# edited by the engine update under test\n";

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
        // `slow-on` holds a version and seconds: on that version, `api` waits that long before
        // it connects, and writes its pid into `slow-on.waiting` first. `fail-on` holds a version `api` refuses to run on. `hold-on` holds a
        // version on which `api` ignores SIGTERM, so stopping it takes the whole stop timeout;
        // it writes its pid into `hold-on.held` once it does.
        let worker = project.join("api.sh");
        std::fs::write(
            &worker,
            format!(
                "#!/bin/sh\nEXE='{exe}'\nSLOW_ON='{slow}'\nFAIL_ON='{fail}'\nHOLD_ON='{hold}'\nVERSION=\"$(\"$EXE\" --version)\"\nif [ -f \"$HOLD_ON\" ] && [ \"$VERSION\" = \"$(cat \"$HOLD_ON\")\" ]; then\n  trap '' TERM\n  echo $$ > \"$HOLD_ON.held\"\nfi\nif [ -f \"$SLOW_ON\" ] && [ \"$VERSION\" = \"$(sed -n 1p \"$SLOW_ON\")\" ]; then\n  echo $$ > \"$SLOW_ON.waiting\"\n  sleep \"$(sed -n 2p \"$SLOW_ON\")\"\nfi\nif [ -f \"$FAIL_ON\" ] && [ \"$VERSION\" = \"$(cat \"$FAIL_ON\")\" ]; then\n  echo \"api: refusing to run on iii $VERSION\" >&2\n  exit 1\nfi\nexec '{test}' --ignored --exact engine_update_worker_fixture --nocapture\n",
                exe = bin.join("iii").display(),
                slow = root.path().join("slow-on").display(),
                fail = root.path().join("fail-on").display(),
                hold = root.path().join("hold-on").display(),
                test = std::env::current_exe().unwrap().display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        // The real file and its lock, with modes of their own, and the name the daemon reads
        // as a symlink to it.
        let real = project.join("compose.real.yaml");
        std::fs::write(
            &real,
            format!(
                "namespace: {namespace}\nstartup_timeout: 60s\nstop_timeout: 5s\nengine:\n  url: ws://127.0.0.1:{port}\n  workers:\n    iii-worker-manager:\n      host: 127.0.0.1\n      port: {port}\ncontainers:\n  api:\n    worker: path://.\n    scripts:\n      run: ./api.sh\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let lock = project.join("compose.real.lock");
        std::fs::write(&lock, "version: 1\ncontainers: {}\n").unwrap();
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink("compose.real.yaml", project.join("worker-compose.yaml"))
            .unwrap();
        Self {
            root,
            namespace,
            port,
            release_port,
            daemon: None,
            env: Vec::new(),
        }
    }

    fn with_env(mut self, name: &'static str, value: &str) -> Self {
        self.env.push((name, value.to_string()));
        self
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    /// The real compose file, as the daemon names its project.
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

    fn backup(&self) -> PathBuf {
        self.record_path().with_file_name("engine-update")
    }

    fn stop_marker(&self) -> PathBuf {
        self.record_path().with_file_name("engine-update.stop")
    }

    /// Waits until `api` ignores SIGTERM (`hold-on`): a stop before it did would be over at
    /// once. Its pid, which leads its process group.
    async fn wait_held(&self) -> i32 {
        let held = self.path("hold-on.held");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(pid) = std::fs::read_to_string(&held)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "api never started\n{}",
                self.output()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn guard_log(&self) -> String {
        std::fs::read_to_string(self.record_path().with_file_name("engine-update-guard.log"))
            .unwrap_or_default()
    }

    fn record(&self) -> Option<Value> {
        let text = std::fs::read(self.record_path()).ok()?;
        serde_json::from_slice(&text).ok()
    }

    fn files(&self) -> Files {
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let compose = self.path("project/compose.real.yaml");
        let lock = self.path("project/compose.real.lock");
        Files {
            binary: hash_of(&std::fs::read(self.path("bin/iii")).unwrap()),
            compose: std::fs::read_to_string(&compose).unwrap(),
            compose_mode: mode(&compose),
            lock: std::fs::read_to_string(&lock).unwrap(),
            lock_mode: mode(&lock),
            linked: std::fs::symlink_metadata(self.path("project/worker-compose.yaml"))
                .unwrap()
                .file_type()
                .is_symlink(),
        }
    }

    /// The command that starts the daemon on whatever `bin/iii` is now, as a supervisor would.
    fn command(&self) -> Command {
        let append = |name: &str| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.path(name))
                .unwrap()
        };
        let mut command = Command::new(self.path("bin/iii"));
        command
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
            .envs(self.env.iter().map(|(name, value)| (*name, value.as_str())))
            .stdin(Stdio::null())
            .stdout(append("daemon.out"))
            .stderr(append("daemon.err"));
        command
    }

    /// Starts the daemon, its output in files as a `nohup` run's would be.
    fn start(&mut self) {
        self.daemon = Some(self.command().spawn().unwrap());
    }

    fn output(&self) -> String {
        let read = |name| std::fs::read_to_string(self.path(name)).unwrap_or_default();
        format!(
            "--- daemon.out\n{}\n--- daemon.err\n{}\n--- guard.log\n{}\n--- record\n{}",
            read("daemon.out"),
            read("daemon.err"),
            self.guard_log(),
            self.record()
                .map(|record| record.to_string())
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

    /// Starts an update to [`NEW`] and answers its operation id.
    async fn update(&self) -> String {
        let operation_id = format!("compose:engine-update-{}", uuid::Uuid::new_v4());
        let accepted = self
            .call_registered(
                "compose::engine-update",
                json!({ "version": NEW, "operation_id": operation_id }),
            )
            .await
            .unwrap_or_else(|error| panic!("engine-update: {error}\n{}", self.output()));
        assert_eq!(accepted["status"], "accepted", "{accepted}");
        operation_id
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

    /// Waits until the record says `ready` of itself.
    async fn wait_record(&mut self, what: &str, ready: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            self.reap();
            if let Some(record) = self.record()
                && ready(&record)
            {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the record never said {what}\n{}", self.output());
    }

    /// Waits for the daemon the test started to exit.
    async fn wait_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            if let Some(status) = self.daemon.as_mut().unwrap().try_wait().unwrap() {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the daemon never exited\n{}", self.output());
    }

    /// Follows the operation on whichever engine runs now, as a client does across the
    /// restart: a new connection, a new observer filtered on the operation, then one read of
    /// `compose::operation` for what came before it.
    async fn follow(&self, operation_id: &str) -> (Follower, Value) {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let client = register_worker(
                &format!("ws://127.0.0.1:{}", self.port),
                InitOptions {
                    metadata: Some(iii_sdk::iii::WorkerMetadata {
                        name: format!("engine-update-follower-{}", uuid::Uuid::new_v4()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
            let (sender, events) = tokio::sync::mpsc::unbounded_channel::<Value>();
            let target = format!("test::engine-update-progress-{}", uuid::Uuid::new_v4());
            client.register_function(
                target.as_str(),
                RegisterFunction::new(move |payload: Value| {
                    let _ = sender.send(payload["input"].clone());
                    Ok::<_, iii_sdk::Error>(Value::Null)
                }),
            );
            let observer = client.observe(
                Source::function(iii_compose::operation::PROGRESS_FUNCTION_ID)
                    .namespace(&self.namespace)
                    .filters(json!({ "input.operation_id": { "$eq": operation_id } }))
                    .capture([Capture::Input]),
                target.as_str(),
            );
            let ready = tokio::time::timeout(Duration::from_secs(5), observer.ready()).await;
            if matches!(ready, Ok(Ok(()))) {
                let follower = Follower {
                    client,
                    observer,
                    events,
                };
                if let Ok(snapshot) = self
                    .call(
                        "compose::operation",
                        json!({ "operation_id": operation_id }),
                    )
                    .await
                {
                    return (follower, snapshot);
                }
                follower.close().await;
            } else {
                client.shutdown_async().await;
            }
            assert!(
                Instant::now() < deadline,
                "could not follow {operation_id}\n{}",
                self.output()
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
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

    /// The `iii compose` daemons of this case that run now, the guard not counted.
    fn daemons(&self) -> Vec<u32> {
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| running(*pid) && is_ours(*pid, self.root.path()))
            .filter(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmdline| {
                    cmdline
                        .split(|byte| *byte == 0)
                        .any(|arg| arg == b"compose")
                })
            })
            .collect()
    }
}

/// An observer of one operation's progress, on one engine.
struct Follower {
    client: IIIClient,
    observer: ObserverHandle,
    events: tokio::sync::mpsc::UnboundedReceiver<Value>,
}

impl Follower {
    /// The events received until one satisfies `last`, that one included.
    async fn until(&mut self, what: &str, last: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            match tokio::time::timeout_at(deadline, self.events.recv()).await {
                Ok(Some(event)) => {
                    let done = last(&event);
                    seen.push(event);
                    if done {
                        return seen;
                    }
                }
                Ok(None) | Err(_) => panic!("no {what} event; got {seen:#?}"),
            }
        }
    }

    /// What else arrives within `wait`: events go through the engine one call each, so one
    /// may come after a later one.
    async fn drain(&mut self, wait: Duration) -> Vec<Value> {
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + wait;
        while let Ok(Some(event)) = tokio::time::timeout_at(deadline, self.events.recv()).await {
            seen.push(event);
        }
        seen
    }

    async fn close(self) {
        let _ = tokio::time::timeout(Duration::from_secs(5), self.observer.dispose()).await;
        self.client.shutdown_async().await;
    }
}

impl Drop for Case {
    /// Stops whichever daemon runs the project now: the one the test started, the one the
    /// guard or a test started, and a guard still waiting.
    fn drop(&mut self) {
        let mut pids = self.daemons();
        if let Some(daemon) = &mut self.daemon
            && daemon.try_wait().ok().flatten().is_none()
        {
            pids.push(daemon.id());
        }
        if let Some(record) = self.record() {
            for key in ["pid", "guard_pid"] {
                if let Some(pid) = record[key].as_u64() {
                    pids.push(pid as u32);
                }
            }
        }
        pids.sort_unstable();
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
        while pids
            .iter()
            .any(|pid| running(*pid) && is_ours(*pid, self.root.path()))
            && Instant::now() < deadline
        {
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
    let mut case = Case::new("keeps", &builds().new).with_env("III_TEST_ENGINE_UPDATE_EDIT", "1");
    // On the new build `api` takes a while, so a client can follow the trial.
    std::fs::write(case.path("slow-on"), format!("{NEW}\n8\n")).unwrap();
    case.start();
    case.wait_ready().await;
    let pid = case.daemon_pid();
    let before = case.files();
    assert!(before.linked);

    // The file named as the symlink is the project's own file.
    let link = case.path("project/worker-compose.yaml");
    let check = case
        .call(
            "compose::engine-check",
            json!({ "file": link.to_string_lossy() }),
        )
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

    // A file that the new build could not start, or that no longer says which engine to run, is
    // refused while its project runs, and the check says so before.
    let text = std::fs::read_to_string(&link).unwrap();
    let request = json!({ "version": NEW, "file": link.to_string_lossy() });
    let section = text.find("engine:\n").unwrap()..text.find("containers:\n").unwrap();
    let mut no_engine = text.clone();
    no_engine.replace_range(section, "");
    for (edited, says, code) in [
        (
            format!("{text}    env_file: [./gone.env]\n"),
            "gone.env",
            "MISSING_ENV_FILE",
        ),
        (no_engine, "engine section", "ENGINE_RESTART_REQUIRED"),
    ] {
        std::fs::write(&link, edited).unwrap();
        let check = case.call("compose::engine-check", request.clone()).await;
        let check = check.unwrap();
        assert_eq!(check["can_update"], false, "{check}");
        let reason = check["reason"].as_str().unwrap();
        assert!(reason.contains(says), "{check}");
        let refused = case
            .call_registered("compose::engine-update", request.clone())
            .await
            .expect_err(code);
        assert!(refused.contains(code), "{refused}");
        assert!(case.record().is_none(), "no update began");
        assert_eq!(case.daemon_pid(), pid);
    }

    // An edited `engine:` section is no reason to refuse an update that moves no worker, and a
    // worker that needs the new build is none either: the update below installs what `api` needs.
    let manifest = format!("name: api\niii_engine_version: \">={NEW}\"\n");
    std::fs::write(case.path("project/iii.worker.yaml"), manifest).unwrap();
    std::fs::write(&link, text.replace("host: 127.0.0.1", "host: localhost")).unwrap();
    let check = case.call("compose::engine-check", request).await.unwrap();
    assert_eq!(check["can_update"], true, "{check}");
    std::fs::write(&link, text).unwrap();

    let operation_id = format!("compose:engine-update-{}", uuid::Uuid::new_v4());
    // Held in its download until another client tried a change.
    std::fs::write(case.path("release/hold"), "").unwrap();
    let accepted = case
        .call_registered(
            "compose::engine-update",
            json!({
                "version": NEW,
                "operation_id": operation_id,
                "file": link.to_string_lossy(),
            }),
        )
        .await
        .unwrap_or_else(|error| panic!("engine-update: {error}\n{}", case.output()));
    assert_eq!(accepted["status"], "accepted", "{accepted}");
    // Another client's change is refused, naming the update it can follow instead: the code is
    // the error's own field, the operation is in the message.
    let refused = case
        .call(
            "compose::remove",
            json!({ "workers": ["api"], "file": link.to_string_lossy() }),
        )
        .await
        .expect_err("a change during the update");
    std::fs::remove_file(case.path("release/hold")).unwrap();
    assert_eq!(
        refused,
        format!(
            "remote error (ENGINE_UPDATE_RUNNING): an engine update is running (operation \
             {operation_id}); try again once it finished"
        )
    );

    // Across the restart, a client connects again, observes again, and reads where the
    // operation is: on trial, with the sequence carried on.
    case.wait_record("verifying", |record| record["phase"] == "verifying")
        .await;
    let (mut follower, snapshot) = case.follow(&operation_id).await;
    assert_eq!(snapshot["status"], "running", "{snapshot}");
    assert_eq!(snapshot["last_event"]["phase"], "verifying", "{snapshot}");
    assert_eq!(
        snapshot["last_event"]["detail"],
        format!("iii {NEW} is up; waiting for 1 worker"),
        "{snapshot}"
    );
    // The same count, as fields: none verified yet, of one, and which one it waits for.
    assert_eq!(snapshot["last_event"]["current"], 0, "{snapshot}");
    assert_eq!(snapshot["last_event"]["total"], 1, "{snapshot}");
    assert_eq!(
        snapshot["last_event"]["awaiting"],
        json!(["api"]),
        "{snapshot}"
    );
    let mut events = follower
        .until("terminal", |event| event["terminal"] == true)
        .await;
    events.extend(follower.drain(Duration::from_secs(3)).await);
    follower.close().await;
    events.sort_by_key(|event| event["sequence"].as_u64());
    let ready = events
        .iter()
        .find(|event| event["phase"] == "ready")
        .unwrap_or_else(|| panic!("no ready event: {events:#?}"));
    assert_eq!(ready["container"], "api", "{ready}");
    assert_eq!(
        ready["detail"],
        format!("Connected to iii {NEW}"),
        "{ready}"
    );
    assert_eq!(
        (&ready["current"], &ready["total"], &ready["awaiting"]),
        (&json!(1), &json!(1), &json!([])),
        "{ready}"
    );
    let terminal = events.last().unwrap();
    assert_eq!(terminal["phase"], "complete", "{terminal}");
    // Every event after the snapshot arrives, none twice: in order once sorted by `sequence`.
    let sequences = events
        .iter()
        .map(|event| event["sequence"].as_u64().unwrap())
        .collect::<Vec<_>>();
    let first = snapshot["last_sequence"].as_u64().unwrap() + 1;
    assert_eq!(
        sequences,
        (first..=terminal["sequence"].as_u64().unwrap()).collect::<Vec<_>>(),
        "{events:#?}\nafter {snapshot}"
    );

    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(
        snapshot["status"],
        "succeeded",
        "{snapshot}\n{}",
        case.output()
    );
    assert_eq!(
        snapshot["results"],
        json!({
            "engine": { "from": OLD, "to": NEW },
            "workers": [],
            "verified": ["api"],
            "excluded": [],
        }),
        "{snapshot}"
    );
    assert_eq!(
        snapshot["last_sequence"], terminal["sequence"],
        "{snapshot}"
    );
    // A client that was away reads the run's events after the fact, across the restart: those
    // the old binary sent, then the new one's, in order and none twice.
    let trail = case
        .call(
            "compose::operation",
            json!({ "operation_id": operation_id, "events": true }),
        )
        .await
        .unwrap_or_else(|error| panic!("operation: {error}"));
    let trail = trail["events"].as_array().cloned().unwrap_or_default();
    let phases = trail
        .iter()
        .map(|event| event["phase"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    let at = |phase: &str| {
        phases
            .iter()
            .position(|seen| *seen == phase)
            .unwrap_or_else(|| panic!("no {phase} event: {trail:#?}"))
    };
    assert_eq!(at("accepted"), 0, "{trail:#?}");
    assert!(at("restarting") < at("verifying"), "{trail:#?}");
    assert!(at("verifying") < at("ready"), "{trail:#?}");
    assert_eq!(at("complete"), trail.len() - 1, "{trail:#?}");
    let sequences = trail
        .iter()
        .map(|event| event["sequence"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert!(
        sequences.windows(2).all(|pair| pair[0] < pair[1]),
        "{sequences:?}"
    );
    assert_eq!(trail.last(), Some(&snapshot["last_event"]));
    assert_eq!(case.exe_version(), NEW);
    assert!(running(pid), "the daemon keeps its pid across the restart");
    assert!(
        case.daemon.as_mut().unwrap().try_wait().unwrap().is_none(),
        "the daemon the test started still runs, now as iii {NEW}\n{}",
        case.output()
    );
    case.wait_ready().await;

    // The update stays, and so do the file and the lock it wrote: through the link, with their
    // modes.
    let after = case.files();
    assert_eq!(
        after.binary,
        hash_of(&std::fs::read(&builds().new).unwrap()),
        "bin/iii is the new build"
    );
    assert_eq!(after.compose, format!("{}{EDITED}", before.compose));
    assert_eq!(after.lock, format!("{}{EDITED}", before.lock));
    assert_eq!(
        (after.compose_mode, after.lock_mode, after.linked),
        (0o640, 0o600, true)
    );
    let record = case.record().expect("the record answers for a day");
    assert_eq!(record["phase"], "complete", "{record}");
    assert_eq!(record["verify"], json!(["api"]), "{record}");
    assert_eq!(record["before"]["api"], "ready", "{record}");
    assert_eq!(record["attempts"], 1, "{record}");
    assert!(
        !case.backup().exists(),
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
    let mut case = Case::new("rolls", &builds().new).with_env("III_TEST_ENGINE_UPDATE_EDIT", "1");
    // `api` refuses to run on the new build only, after a while.
    std::fs::write(case.path("fail-on"), NEW).unwrap();
    std::fs::write(case.path("slow-on"), format!("{NEW}\n6\n")).unwrap();
    case.start();
    case.wait_ready().await;

    // A change that holds the project refuses the update, which names it and starts nothing.
    // A restart called without a progress stream is no operation a client can follow: it is
    // named by its function only.
    std::fs::write(case.path("slow-on"), format!("{OLD}\n6\n")).unwrap();
    let waiting = case.path("slow-on.waiting");
    let _ = std::fs::remove_file(&waiting);
    // `compose::status` answers before the daemon registers the change functions, which come
    // once the project is up.
    let restart = case.call_registered("compose::restart", json!({ "container": "api" }));
    let refused = async {
        // Once `api` waits on its restart, the restart holds the project's mutation lock until
        // it connects. (`compose::status` answers PROJECT_BUSY only after 2 s of it.)
        let deadline = Instant::now() + Duration::from_secs(30);
        while !waiting.exists() {
            assert!(
                Instant::now() < deadline,
                "api never restarted\n{}",
                case.output()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        case.call("compose::engine-update", json!({ "version": NEW }))
            .await
    };
    let (restarted, refused) = tokio::join!(restart, refused);
    restarted.unwrap_or_else(|error| panic!("restart: {error}\n{}", case.output()));
    let project = case
        .path("project/compose.real.yaml")
        .canonicalize()
        .unwrap();
    assert_eq!(
        refused.expect_err("an update behind a restart"),
        format!(
            "remote error (MUTATION_IN_PROGRESS): compose::restart is running on {}; try again \
             once it finished",
            project.display()
        )
    );
    assert!(case.record().is_none(), "no update began");
    std::fs::write(case.path("slow-on"), format!("{NEW}\n6\n")).unwrap();
    case.wait_ready().await;

    let pid = case.daemon_pid();
    let before = case.files();
    assert_eq!(
        before.binary,
        hash_of(&std::fs::read(&builds().old).unwrap())
    );

    let operation_id = case.update().await;

    // The new engine announces the rollback before it restarts the old one.
    case.wait_record("verifying", |record| record["phase"] == "verifying")
        .await;
    let (mut follower, snapshot) = case.follow(&operation_id).await;
    assert_eq!(snapshot["status"], "running", "{snapshot}");
    let events = follower
        .until("rolling-back", |event| event["phase"] == "rolling-back")
        .await;
    follower.close().await;
    assert_eq!(
        events.last().unwrap()["detail"],
        format!("Rolling back to iii {OLD}: api failed on iii {NEW}"),
        "{events:#?}"
    );

    // Then the old engine: a client connects a second time, and reads the outcome.
    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(
        snapshot["status"],
        "failed",
        "{snapshot}\n{}",
        case.output()
    );
    assert_eq!(snapshot["last_event"]["terminal"], true, "{snapshot}");
    assert_eq!(
        snapshot["last_event"]["detail"],
        format!("rolled back to {OLD}: api failed on iii {NEW}"),
        "{snapshot}"
    );
    // Failed too, the same fields: nothing verified before api failed.
    assert_eq!(
        snapshot["results"],
        json!({
            "engine": { "from": OLD, "to": NEW },
            "workers": [],
            "verified": [],
            "excluded": [],
        }),
        "{snapshot}"
    );
    assert_eq!(case.exe_version(), OLD, "the old build is back");
    assert!(
        running(pid),
        "the daemon keeps its pid across both restarts"
    );
    case.wait_ready().await;
    // The old binary, and the file and lock the update had changed, as they were.
    assert_eq!(case.files(), before);
    assert!(
        !case.backup().exists(),
        "the saved copies go with the update"
    );
    let record = case.record().unwrap();
    assert_eq!(record["phase"], "failed", "{record}");
    assert_eq!(record["rollback_announced"], true, "{record}");

    // The daemon takes changes again.
    let accepted = case.call("compose::engine-check", json!({})).await.unwrap();
    assert_eq!(accepted["current"], OLD, "{accepted}");
}

/// A script that says it is the release and answers the self-test as `self_test` says, then
/// does `rest` on anything else.
fn fake_build(name: &str, self_test: &str, rest: &str) -> (tempfile::TempDir, PathBuf) {
    let scratch = tempfile::Builder::new()
        .prefix(&format!("engine-update-{name}-"))
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let script = scratch.path().join("iii");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo {NEW}; exit 0; fi\nif [ -n \"$III_COMPOSE_ENGINE_UPDATE_SELFTEST\" ]; then\n{self_test}\nfi\n{rest}\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (scratch, script)
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_new_build_that_dies_before_it_reads_the_record_is_rolled_back_by_the_guard() {
    // It passes the checks before the swap, and dies on anything else: nothing of the new
    // binary ever runs.
    let (_scratch, broken) = fake_build(
        "dies",
        "echo 'engine-update selftest ok: a test build'; exit 0",
        "exit 1",
    );
    let mut case = Case::new("guard", &broken);
    case.start();
    case.wait_ready().await;
    let pid = case.daemon_pid();
    let before = case.files();

    let operation_id = case.update().await;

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
    let guard = case.guard_log();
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
    assert_eq!(case.files(), before);
    assert!(!case.backup().exists());
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_new_build_that_fails_its_self_test_is_never_installed() {
    let (_scratch, broken) = fake_build(
        "selftest",
        "echo 'error: this build cannot read worker-compose.yaml' >&2; exit 2",
        "exit 1",
    );
    let mut case = Case::new("selftest", &broken);
    case.start();
    case.wait_ready().await;
    let pid = case.daemon_pid();
    let before = case.files();

    let operation_id = case.update().await;
    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(
        snapshot["status"],
        "failed",
        "{snapshot}\n{}",
        case.output()
    );
    assert_eq!(
        snapshot["last_event"]["detail"],
        format!(
            "the downloaded iii {NEW} failed its self-test on this project (exit status: 2): \
             error: this build cannot read worker-compose.yaml"
        ),
        "{snapshot}"
    );
    // Nothing stopped and nothing changed.
    assert!(
        case.daemon.as_mut().unwrap().try_wait().unwrap().is_none(),
        "the daemon never restarted\n{}",
        case.output()
    );
    assert_eq!(case.daemon_pid(), pid);
    assert_eq!(case.files(), before);
    assert!(case.record().is_none(), "no update was recorded");
    assert!(!case.backup().exists());
    assert!(
        case.guard_log().is_empty(),
        "no guard was started for an update that never swaps"
    );
    case.wait_ready().await;
}

/// The new build stops itself at `point` and stays stopped: the guard must kill it, put the old
/// build back and start it, with `reason`.
async fn a_new_build_that_hangs(name: &str, point: &str, reason: &str) {
    let mut case = Case::new(name, &builds().new)
        .with_env("III_TEST_ENGINE_UPDATE_FAST", "1")
        .with_env("III_TEST_ENGINE_UPDATE_CRASH", point);
    case.start();
    case.wait_ready().await;
    let pid = case.daemon_pid();
    let before = case.files();

    let operation_id = case.update().await;
    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(
        snapshot["status"],
        "failed",
        "{snapshot}\n{}",
        case.output()
    );
    assert_eq!(
        snapshot["last_event"]["detail"],
        format!("rolled back to {OLD}: {reason}"),
        "{snapshot}"
    );
    let status = case.wait_exit().await;
    assert_eq!(
        status.signal(),
        Some(nix::sys::signal::Signal::SIGKILL as i32),
        "the guard killed the hung build\n{}",
        case.output()
    );
    let guard = case.guard_log();
    assert!(
        guard.contains(&format!("rolling back: {reason}")),
        "{guard}"
    );
    assert!(
        guard.contains(&format!("started iii {OLD} again")),
        "{guard}"
    );
    let record = case.record().unwrap();
    let restarted = record["pid"].as_u64().unwrap() as u32;
    assert_ne!(restarted, pid);
    assert!(running(restarted));
    assert_eq!(case.exe_version(), OLD, "the old build is back");
    case.wait_ready().await;
    assert_eq!(case.files(), before);
    assert!(!case.backup().exists());
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_new_build_that_hangs_before_it_counts_its_attempt_is_killed_and_rolled_back() {
    // It hangs while it holds the record's lock: the guard must not wait for it.
    a_new_build_that_hangs(
        "hang-start",
        "stop-before-hook",
        &format!("iii {NEW} did not start within 15s"),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_new_build_that_hangs_while_its_project_starts_is_killed_and_rolled_back() {
    a_new_build_that_hangs(
        "hang-up",
        "stop-in-up",
        &format!("iii {NEW} stopped responding while its project started"),
    )
    .await;
}

/// Plays systemd with `Restart=always`: starts the daemon again each time it exits, `times`
/// times at most, and answers the exit statuses.
async fn supervise(
    case: &mut Case,
    times: usize,
    until: impl Fn(&Case) -> bool,
) -> Vec<ExitStatus> {
    let mut exits = Vec::new();
    while exits.len() < times && !until(case) {
        let status = case.wait_exit().await;
        exits.push(status);
        tokio::time::sleep(Duration::from_millis(300)).await;
        case.start();
    }
    exits
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_new_build_that_crashes_under_a_supervisor_is_rolled_back_after_three_attempts() {
    let mut case = Case::new("crash-loop", &builds().new)
        .with_env("III_TEST_ENGINE_UPDATE_FAST", "1")
        .with_env("III_TEST_ENGINE_UPDATE_SUPERVISOR", "systemd")
        .with_env("III_TEST_ENGINE_UPDATE_CRASH", "after-hook");
    case.start();
    case.wait_ready().await;
    let before = case.files();

    let operation_id = case.update().await;
    let exits = supervise(&mut case, 3, |_| false).await;
    assert!(
        exits.iter().all(|status| status.code() == Some(70)),
        "each start of the new build crashed after it counted itself: {exits:?}\n{}",
        case.output()
    );
    // The fourth start is out of attempts: it puts the old build back and execs it.
    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(
        snapshot["status"],
        "failed",
        "{snapshot}\n{}",
        case.output()
    );
    assert_eq!(
        snapshot["last_event"]["detail"],
        format!("rolled back to {OLD}: iii {NEW} did not start after 3 attempts"),
        "{snapshot}"
    );
    let record = case.record().unwrap();
    assert_eq!(record["attempts"], 3, "{record}");
    assert_eq!(record["pid"].as_u64().unwrap() as u32, case.daemon_pid());
    assert!(
        case.daemon.as_mut().unwrap().try_wait().unwrap().is_none(),
        "the fourth start runs on as the old build"
    );
    assert_eq!(case.exe_version(), OLD);
    case.wait_ready().await;
    assert_eq!(case.files(), before);
    assert!(!case.backup().exists());
    assert!(
        !case.guard_log().contains("started iii"),
        "under a supervisor the guard starts nothing itself: {}",
        case.guard_log()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_damaged_record_puts_the_old_build_back_and_ends_the_update() {
    let mut case = Case::new("damaged", &builds().new)
        .with_env("III_TEST_ENGINE_UPDATE_FAST", "1")
        .with_env("III_TEST_ENGINE_UPDATE_SUPERVISOR", "systemd")
        .with_env("III_TEST_ENGINE_UPDATE_CRASH", "after-hook");
    case.start();
    case.wait_ready().await;
    let before = case.files();

    let operation_id = case.update().await;
    let status = case.wait_exit().await;
    assert_eq!(status.code(), Some(70), "{}", case.output());
    assert_eq!(case.exe_version(), NEW);
    // The record no longer reads as one: valid JSON, of no phase there is.
    let mut record = case.record().unwrap();
    record["phase"] = json!("exploded");
    let staged = case.record_path().with_extension("json.test");
    std::fs::write(&staged, record.to_string()).unwrap();
    // As the update writes one: a record others could write is refused, not read as damaged.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::rename(&staged, case.record_path()).unwrap();
    // The supervisor starts the new build again: it must not take the record for no update.
    case.start();

    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(
        snapshot["status"],
        "failed",
        "{snapshot}\n{}",
        case.output()
    );
    assert_eq!(
        snapshot["last_event"]["detail"],
        format!("rolled back to {OLD}: the update's record was damaged"),
        "{snapshot}"
    );
    assert_eq!(case.exe_version(), OLD, "the old build is back");
    case.wait_ready().await;
    assert_eq!(case.files(), before);
    assert!(!case.backup().exists());
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_stop_during_the_trial_rolls_back_and_starts_nothing() {
    let mut case = Case::new("stopped", &builds().new).with_env("III_TEST_ENGINE_UPDATE_EDIT", "1");
    // On the new build `api` takes long enough to stop the daemon while it waits.
    std::fs::write(case.path("slow-on"), format!("{NEW}\n60\n")).unwrap();
    case.start();
    case.wait_ready().await;
    let pid = case.daemon_pid();
    let before = case.files();

    let operation_id = case.update().await;
    let trial = case
        .wait_record("verifying", |record| record["phase"] == "verifying")
        .await;
    assert_eq!(trial["pid"].as_u64().unwrap() as u32, pid, "{trial}");

    // A second start of the project is refused while this daemon runs the update, and changes
    // nothing of it.
    let second = case
        .command()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!second.status.success(), "{second:?}");
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(
        said.contains(&format!(
            "iii process {pid} is updating this project's engine (operation {operation_id})"
        )),
        "{said}"
    );
    let now = case.record().unwrap();
    for key in [
        "operation_id",
        "phase",
        "pid",
        "pid_birth",
        "attempts",
        "guard_pid",
    ] {
        assert_eq!(now[key], trial[key], "{key}: {now}");
    }

    // The operator stops the daemon: the old build, file and lock go back, and nothing starts.
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGTERM,
    )
    .unwrap();
    // It exits as any stopped daemon does.
    case.wait_exit().await;
    let record = case.record().unwrap();
    assert_eq!(record["phase"], "failed", "{record}");
    assert_eq!(record["no_restart"], true, "{record}");
    let detail =
        format!("rolled back to {OLD}: the engine was stopped while the update was being checked");
    assert_eq!(record["outcome"]["detail"], detail, "{record}");
    assert_eq!(case.exe_version(), OLD, "the old build is back");
    assert_eq!(case.files(), before);
    assert!(!case.backup().exists());
    // The guard leaves without starting anything.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !case.guard_log().contains("leaving") && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(case.guard_log().contains("leaving"), "{}", case.output());
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        case.daemons().is_empty(),
        "nothing started the daemon again: {:?}\n{}",
        case.daemons(),
        case.output()
    );
    assert!(
        !case.guard_log().contains("started iii"),
        "{}",
        case.guard_log()
    );

    // Started again by hand, the old build answers for the update.
    case.start();
    case.wait_ready().await;
    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(snapshot["status"], "failed", "{snapshot}");
    assert_eq!(snapshot["last_event"]["detail"], detail, "{snapshot}");
}

/// A double Ctrl+C during the trial, with no supervisor: the second signal ends the daemon at
/// once, past its teardown, but the first already wrote the stop into the record. The guard
/// puts the old build, file and lock back, ends the update, and starts nothing.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_double_ctrl_c_during_the_trial_restores_the_old_build_and_starts_nothing() {
    let mut case = Case::new("double-stop", &builds().new)
        .with_env("III_TEST_ENGINE_UPDATE_EDIT", "1")
        .with_env("III_TEST_ENGINE_UPDATE_FAST", "1");
    // On the new build `api` waits before it connects, and ignores SIGTERM: the teardown the
    // first Ctrl+C starts takes the whole stop timeout, so the second one ends it early.
    std::fs::write(case.path("slow-on"), format!("{NEW}\n60\n")).unwrap();
    std::fs::write(case.path("hold-on"), NEW).unwrap();
    case.start();
    case.wait_ready().await;
    let pid = case.daemon_pid();
    let before = case.files();

    let operation_id = case.update().await;
    case.wait_record("verifying", |record| record["phase"] == "verifying")
        .await;
    let api = case.wait_held().await;
    let interrupt = || {
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGINT,
        )
    };
    interrupt().unwrap();
    // Past the window in which a repeat counts as the same press.
    tokio::time::sleep(Duration::from_millis(600)).await;
    interrupt().unwrap();
    let status = case.wait_exit().await;
    // 130: the forced exit, not the end of an orderly teardown.
    assert_eq!(status.code(), Some(130), "{status:?}\n{}", case.output());

    let detail =
        format!("rolled back to {OLD}: the engine was stopped while the update was being checked");
    let deadline = Instant::now() + Duration::from_secs(30);
    let ended = loop {
        if let Some(record) = case.record()
            && record["phase"] == "failed"
        {
            break record;
        }
        assert!(Instant::now() < deadline, "never ended\n{}", case.output());
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(ended["no_restart"], true, "{ended}");
    assert_eq!(ended["outcome"]["detail"], detail, "{ended}");
    // The guard ends the record first, then drops the backup and logs it.
    let settled = "ended the update as rolled back, starting nothing";
    while !case.guard_log().contains(settled) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(case.guard_log().contains(settled), "{}", case.output());
    assert_eq!(case.exe_version(), OLD, "the old build is back");
    assert_eq!(case.files(), before);
    assert!(!case.backup().exists());
    // Nothing starts it again.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(
        case.daemons().is_empty(),
        "nothing started the daemon again: {:?}\n{}",
        case.daemons(),
        case.output()
    );
    assert!(
        !case.guard_log().contains("started iii"),
        "{}",
        case.guard_log()
    );
    assert!(
        !case.stop_marker().exists(),
        "the stop's marker went with it"
    );
    // `api` ignored SIGTERM; the daemon's reaper kills its group past the stop grace.
    let deadline = Instant::now() + Duration::from_secs(20);
    while group_alive(api) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(!group_alive(api), "api (pid {api}) outlived the daemon");

    // Started again by hand, the old build answers for the update.
    case.start();
    case.wait_ready().await;
    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(snapshot["status"], "failed", "{snapshot}");
    assert_eq!(snapshot["last_event"]["detail"], detail, "{snapshot}");
}

/// The same double Ctrl+C under a supervisor (`Restart=on-failure`): the 130 it exits with is a
/// failure, so the supervisor starts the daemon again at once. That start finds the stop, puts
/// the old build, file and lock back, ends the update, and exits 0 without serving, which the
/// supervisor leaves stopped. The guard starts nothing.
#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(engine_update)]
async fn a_double_ctrl_c_under_a_supervisor_ends_the_update_on_its_restart_and_serves_nothing() {
    let mut case = Case::new("double-stop-supervised", &builds().new)
        .with_env("III_TEST_ENGINE_UPDATE_EDIT", "1")
        .with_env("III_TEST_ENGINE_UPDATE_FAST", "1")
        .with_env("III_TEST_ENGINE_UPDATE_SUPERVISOR", "systemd");
    std::fs::write(case.path("slow-on"), format!("{NEW}\n60\n")).unwrap();
    std::fs::write(case.path("hold-on"), NEW).unwrap();
    case.start();
    case.wait_ready().await;
    let pid = case.daemon_pid();
    let before = case.files();

    let operation_id = case.update().await;
    case.wait_record("verifying", |record| record["phase"] == "verifying")
        .await;
    case.wait_held().await;
    let interrupt = || {
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGINT,
        )
    };
    interrupt().unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    interrupt().unwrap();
    let status = case.wait_exit().await;
    assert_eq!(status.code(), Some(130), "{status:?}\n{}", case.output());

    // As systemd does, about 100 ms later, with whatever binary is at the path.
    tokio::time::sleep(Duration::from_millis(100)).await;
    case.start();
    let status = case.wait_exit().await;
    assert_eq!(
        status.code(),
        Some(0),
        "the restart serves nothing: {status:?}\n{}",
        case.output()
    );
    assert!(
        case.output().contains("nothing started"),
        "{}",
        case.output()
    );
    let ended = case.record().unwrap();
    assert_eq!(ended["phase"], "failed", "{ended}");
    assert_eq!(ended["no_restart"], true, "{ended}");
    assert_eq!(
        ended["outcome"]["detail"],
        format!("rolled back to {OLD}: the engine was stopped while the update was being checked"),
        "{ended}"
    );
    assert_eq!(case.exe_version(), OLD, "the old build is back");
    assert_eq!(case.files(), before);
    assert!(!case.backup().exists());
    assert!(!case.stop_marker().exists());
    // The guard leaves without starting anything.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !case.guard_log().contains("leaving") && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(case.guard_log().contains("leaving"), "{}", case.guard_log());
    assert!(
        !case.guard_log().contains("started iii"),
        "{}",
        case.guard_log()
    );
    assert!(case.daemons().is_empty(), "{:?}", case.daemons());

    // The next start serves the old build, which answers for the update.
    case.start();
    case.wait_ready().await;
    let snapshot = case.wait_finished(&operation_id).await;
    assert_eq!(snapshot["status"], "failed", "{snapshot}");
}

/// Whether the process `pid` runs, or any of the group it leads.
fn group_alive(pid: i32) -> bool {
    use nix::{sys::signal, unistd::Pid};
    running(pid as u32) || signal::killpg(Pid::from_raw(pid), None).is_ok()
}
