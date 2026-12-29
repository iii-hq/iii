// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The functions a bundle registers, read before it is published so the registry lists them: a
//! temporary engine on a free local port, the bundle's `scripts.start` against it, and what the
//! engine then lists. The worker runs in a copy of the bundle under the project's `.iii/` (so
//! dependencies installed at the project's root are found, as in npm workspaces), with those
//! installed in its folder linked in: what runs is what is published, and its folder is left as it
//! was. It sees `PATH`, `HOME` and `III_URL` and little else, and an empty `.env` stops
//! python-dotenv at the copy, so a CI's secrets never reach it through the environment. It still
//! has the network: a worker that connects to a fixed address at boot does so here too.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command};

/// How long a worker has to register its first function.
const FIRST: Duration = Duration::from_secs(30);
/// How long its list must stay the same to count as complete.
const SETTLED: Duration = Duration::from_secs(2);
/// How long after `FIRST` a list may keep changing before the read gives up.
const MOST: Duration = Duration::from_secs(30);
/// What the worker may see of this process's environment: enough to find its runtime and its
/// installed dependencies.
const KEPT_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "NODE_PATH",
    "VIRTUAL_ENV",
    "PYTHONPATH",
];
/// What the bundle leaves out and the worker loads: linked into its copy from the worker's folder.
const DEPENDENCIES: &[&str] = &["node_modules", ".venv"];
/// How much of the worker's stderr is kept to say why it stopped.
const KEPT_STDERR: usize = 16 * 1024;

/// The worker's process (group) while it runs and its temporary folder, both gone when the build is
/// interrupted.
static RUNNING: Mutex<Option<u32>> = Mutex::new(None);
static SCRATCH: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The registry's rows for the functions `bundle` (packed from `dir`) registers when started with
/// `start` in a copy under `work` (the project's `.iii/`), or `[]` with a warning saying why they
/// could not be read: publishing goes on either way.
pub async fn read(key: &str, dir: &Path, bundle: &[u8], start: &str, work: &Path) -> Vec<Value> {
    match capture(dir, bundle, start, work, FIRST).await {
        Ok(rows) => {
            println!(
                "{key}  {} function{} read from a run of `{start}`",
                rows.len(),
                if rows.len() == 1 { "" } else { "s" }
            );
            rows
        }
        Err(why) => {
            eprintln!(
                "warning: {key}: no functions read, so the registry lists none for this version: {why}\n  `iii build --publish` runs `{start}` in a copy of the bundle under .iii/, with the dependencies installed in its folder or above and only PATH, HOME and III_URL set"
            );
            Vec::new()
        }
    }
}

async fn capture(
    dir: &Path,
    bundle: &[u8],
    start: &str,
    work: &Path,
    first: Duration,
) -> Result<Vec<Value>, String> {
    exit_on_interrupt();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map_err(|e| format!("no free local port: {e}"))?
        .port();
    // The engine's settings and the worker's copy, never in the worker's folder.
    let scratch = work.join("functions").join(port.to_string());
    *SCRATCH.lock().unwrap() = Some(scratch.clone());
    let copy = scratch.join("worker");
    let result = match unpack(bundle, dir, &copy) {
        Ok(()) => with_engine(&scratch.join("settings"), port, &copy, start, first).await,
        Err(e) => Err(e),
    };
    SCRATCH.lock().unwrap().take();
    let _ = std::fs::remove_dir_all(&scratch);
    let _ = std::fs::remove_dir(work.join("functions"));
    result
}

/// `bundle` unpacked in `to`, with the dependencies installed in `dir` linked in.
fn unpack(bundle: &[u8], dir: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to)
        .and_then(|()| tar::Archive::new(flate2::read::GzDecoder::new(bundle)).unpack(to))
        .map_err(|e| format!("the bundle could not be unpacked to run it: {e}"))?;
    for name in DEPENDENCIES {
        if let Ok(installed) = std::fs::canonicalize(dir.join(name)) {
            link(&installed, &to.join(name))
                .map_err(|e| format!("{name} could not be linked into the bundle's copy: {e}"))?;
        }
    }
    // The copy sits inside the project, and python-dotenv's `load_dotenv()` looks for a `.env` up
    // the parent folders: an empty one here (the bundle never holds one) stops it at the copy.
    std::fs::write(to.join(".env"), "")
        .map_err(|e| format!("the bundle's copy could not be written: {e}"))
}

#[cfg(unix)]
fn link(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[cfg(windows)]
fn link(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(original, link)
}

/// Ctrl-C or SIGTERM ends the build, with the worker that runs. The temporary engine listens for
/// both to shut itself down, and a listener stays for the rest of the process: without this one
/// the build would go on, and publish, after either.
fn exit_on_interrupt() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            if let (Ok(mut interrupt), Ok(mut terminate)) = (
                signal(SignalKind::interrupt()),
                signal(SignalKind::terminate()),
            ) {
                iii_compose_base::task::spawn(async move {
                    let code = tokio::select! {
                        _ = interrupt.recv() => 130,
                        _ = terminate.recv() => 143,
                    };
                    if let Some(pid) = RUNNING.lock().unwrap().take() {
                        kill_group(pid);
                    }
                    if let Some(scratch) = SCRATCH.lock().unwrap().take() {
                        let _ = std::fs::remove_dir_all(&scratch);
                        let _ = scratch.parent().map(std::fs::remove_dir);
                    }
                    std::process::exit(code);
                });
            }
        }
        // ponytail: on Windows the worker outlives an interrupted build. Upgrade: a job object,
        // as iii-compose's process module does.
        #[cfg(windows)]
        iii_compose_base::task::spawn(async {
            let _ = tokio::signal::ctrl_c().await;
            std::process::exit(130);
        });
    });
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pid as i32),
        nix::sys::signal::Signal::SIGKILL,
    );
}

/// Starts an engine on a port of this computer, with the settings of its
/// workers in a folder. Gives what stops it.
pub type TemporaryEngine =
    fn(PathBuf, u16) -> BoxFuture<'static, anyhow::Result<BoxFuture<'static, ()>>>;

static TEMPORARY_ENGINE: OnceLock<TemporaryEngine> = OnceLock::new();

/// The engine that `iii build --publish` reads the functions of a worker with.
pub(crate) fn set_temporary_engine(start: TemporaryEngine) {
    let _ = TEMPORARY_ENGINE.set(start);
}

fn temporary_engine() -> TemporaryEngine {
    #[cfg(test)]
    set_temporary_engine(tests::engine);
    *TEMPORARY_ENGINE.get().expect("the program sets it")
}

async fn with_engine(
    settings: &Path,
    port: u16,
    dir: &Path,
    start: &str,
    first: Duration,
) -> Result<Vec<Value>, String> {
    let failed = |e: anyhow::Error| format!("the temporary engine did not start: {e}");
    let stop = temporary_engine()(settings.to_path_buf(), port)
        .await
        .map_err(failed)?;
    let url = format!("ws://127.0.0.1:{port}");
    let reader = iii_sdk::register_worker(
        &url,
        iii_sdk::InitOptions {
            identity: iii_sdk::WorkerIdentityMode::Explicit,
            ..Default::default()
        },
    );
    let result = run(&reader, dir, start, &url, first).await;
    reader.shutdown_async().await;
    stop.await;
    result
}

async fn run(
    reader: &iii_sdk::IIIClient,
    dir: &Path,
    start: &str,
    url: &str,
    first: Duration,
) -> Result<Vec<Value>, String> {
    // What the engine lists before the worker starts is not the worker's.
    let deadline = Instant::now() + Duration::from_secs(10);
    let before = loop {
        match list(reader).await {
            Ok(ids) => break ids,
            Err(e) if Instant::now() > deadline => {
                return Err(format!("the temporary engine did not answer: {e}"));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    };

    let mut worker = Worker::start(dir, start, url)?;
    let started = Instant::now();
    let (mut seen, mut since): (Vec<String>, Instant) = (Vec::new(), Instant::now());
    loop {
        if let Some(status) = worker.exited() {
            return Err(format!(
                "it exited ({status}) before registering its functions{}",
                worker.said().await
            ));
        }
        let mut ids = list(reader).await?;
        ids.retain(|id| !before.contains(id));
        if ids != seen {
            (seen, since) = (ids, Instant::now());
        } else if !seen.is_empty() && since.elapsed() >= SETTLED {
            break;
        }
        if !seen.is_empty() && started.elapsed() > first + MOST {
            return Err(format!(
                "its functions kept changing for {} s",
                (first + MOST).as_secs()
            ));
        }
        if seen.is_empty() && started.elapsed() > first {
            return Err(format!(
                "it registered no function within {} s{}",
                first.as_secs(),
                worker.said().await
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let mut rows = Vec::new();
    for ids in seen.chunks(32) {
        let answer = call(
            reader,
            "engine::functions::info",
            json!({"function_ids": ids}),
        )
        .await?;
        for detail in answer["functions"].as_array().into_iter().flatten() {
            if detail.get("error").is_none() {
                rows.push(row(detail));
            }
        }
    }
    Ok(rows)
}

/// The ids `engine::functions::list` gives, sorted.
async fn list(reader: &iii_sdk::IIIClient) -> Result<Vec<String>, String> {
    let answer = call(reader, "engine::functions::list", json!({})).await?;
    let mut ids: Vec<String> = answer["functions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["function_id"].as_str().map(str::to_owned))
        .collect();
    ids.sort();
    Ok(ids)
}

async fn call(reader: &iii_sdk::IIIClient, id: &str, input: Value) -> Result<Value, String> {
    reader
        .call(iii_sdk::CallRequest {
            timeout_ms: Some(5_000),
            ..iii_sdk::CallRequest::new(id, input)
        })
        .await
        .map_err(|e| format!("{id}: {e}"))
}

/// A registry function row from an `engine::functions::info` detail, as the Workers release
/// pipeline writes it: a missing description or schema is empty, the observe fields only when set.
fn row(detail: &Value) -> Value {
    let object = |key: &str| match &detail[key] {
        Value::Object(_) => detail[key].clone(),
        _ => json!({}),
    };
    let mut row = json!({
        "name": detail["function_id"],
        "description": detail["description"].as_str().unwrap_or_default(),
        "request_schema": object("request_schema"),
        "response_schema": object("response_schema"),
        "metadata": object("metadata"),
    });
    for key in ["args_format", "private", "observable"] {
        if let Some(value) = detail.get(key) {
            row[key] = value.clone();
        }
    }
    row
}

/// What a worker's stderr says went wrong: its last line naming an error (`Error: …`,
/// `ModuleNotFoundError: …`), else its last three lines.
fn summary(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let error = lines.iter().rev().find(|l| {
        !l.starts_with("at ")
            && l.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word.ends_with("Error"))
    });
    let said = match error {
        Some(line) => line.to_string(),
        None => lines[lines.len().saturating_sub(3)..].join(" | "),
    };
    said.chars().take(400).collect()
}

/// The worker's process, in its own process group so stopping it stops what it spawned too. Its
/// stderr is read as it comes (a full pipe would stall it), keeping the end.
struct Worker {
    child: tokio::process::Child,
    /// The process group, kept after the shell exits: what it spawned may still run.
    group: Option<u32>,
    stderr: Arc<Mutex<Vec<u8>>>,
    reading: tokio::task::JoinHandle<()>,
}

impl Worker {
    fn start(dir: &Path, start: &str, url: &str) -> Result<Self, String> {
        let mut command = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(start);
            c
        } else {
            let mut c = Command::new("sh");
            c.arg("-c").arg(start);
            c
        };
        command
            .current_dir(dir)
            .env_clear()
            .envs(
                KEPT_ENV
                    .iter()
                    .filter_map(|k| Some((k, std::env::var_os(k)?))),
            )
            .env("III_URL", url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        // ponytail: on Windows only the shell is stopped, not what it spawned. Upgrade: a job
        // object, as iii-compose's process module does.
        let mut child = command
            .spawn()
            .map_err(|e| format!("`{start}` did not start: {e}"))?;
        let group = child.id();
        *RUNNING.lock().unwrap() = group;
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let mut pipe = child.stderr.take();
        let kept = stderr.clone();
        let reading = iii_compose_base::task::spawn(async move {
            let Some(pipe) = pipe.as_mut() else { return };
            let mut chunk = [0u8; 8192];
            while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
                let mut kept = kept.lock().unwrap();
                kept.extend_from_slice(&chunk[..n]);
                let over = kept.len().saturating_sub(KEPT_STDERR);
                kept.drain(..over);
            }
        });
        Ok(Self {
            child,
            group,
            stderr,
            reading,
        })
    }

    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// What the worker wrote to stderr, once it is stopped, to say why it failed.
    async fn said(&mut self) -> String {
        self.stop();
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut self.reading).await;
        let text = String::from_utf8_lossy(&self.stderr.lock().unwrap()).into_owned();
        match summary(&text) {
            said if said.is_empty() => String::new(),
            said => format!("; it said: {said}"),
        }
    }

    fn stop(&mut self) {
        // Held through the kill, so an interrupt that exits the build waits for it.
        let mut running = RUNNING.lock().unwrap();
        #[cfg(unix)]
        if let Some(group) = self.group {
            kill_group(group);
        }
        running.take();
        drop(running);
        let _ = self.child.start_kill();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
        self.reading.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine of the program (`engine/src/main.rs`).
    pub(super) fn engine(
        settings: PathBuf,
        port: u16,
    ) -> BoxFuture<'static, anyhow::Result<BoxFuture<'static, ()>>> {
        Box::pin(async move {
            let engine = iii::EngineBuilder::new()
                .add_worker(
                    "configuration",
                    Some(json!({"adapter": {"name": "fs", "config": {"directory": settings}}})),
                )
                .add_worker(
                    "iii-worker-manager",
                    Some(json!({"host": "127.0.0.1", "port": port})),
                )
                .build()
                .await?;
            let mut started = Ok(());
            for worker in engine.running() {
                started = worker
                    .worker
                    .start_background_tasks(
                        worker.shutdown_tx.subscribe(),
                        worker.shutdown_tx.clone(),
                    )
                    .await;
                if started.is_err() {
                    break;
                }
            }
            if let Err(e) = started {
                let _ = engine.destroy().await;
                return Err(e);
            }
            let stop: BoxFuture<'static, ()> = Box::pin(async move {
                let _ = engine.destroy().await;
            });
            Ok(stop)
        })
    }

    /// A `.tar.gz` of `files`, as a bundle is.
    fn tarball(files: &[(&str, &str)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        for (path, text) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, path, text.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn a_row_has_what_the_registry_reads_and_empty_defaults() {
        let full = row(&json!({
            "function_id": "orders::create",
            "namespace": "default",
            "worker_name": "orders",
            "description": "Creates an order",
            "request_schema": {"type": "object"},
            "response_schema": {"type": "object"},
            "metadata": {"tags": ["orders"]},
            "args_format": {"type": "object"},
            "private": true,
            "observable": false,
            "observer_count": 0
        }));
        assert_eq!(
            full,
            json!({
                "name": "orders::create",
                "description": "Creates an order",
                "request_schema": {"type": "object"},
                "response_schema": {"type": "object"},
                "metadata": {"tags": ["orders"]},
                "args_format": {"type": "object"},
                "private": true,
                "observable": false
            })
        );
        let bare = row(&json!({"function_id": "orders::ping", "observer_count": 0}));
        assert_eq!(
            bare,
            json!({
                "name": "orders::ping",
                "description": "",
                "request_schema": {},
                "response_schema": {},
                "metadata": {}
            })
        );
    }

    #[test]
    fn the_summary_is_the_line_naming_the_error() {
        let node = "node:internal/modules/package_json_reader:343\n  throw new ERR_MODULE_NOT_FOUND(packageName, fileURLToPath(base), null);\n        ^\n\nError [ERR_MODULE_NOT_FOUND]: Cannot find package 'iii-sdk' imported from /w/index.mjs\n    at Object.getPackageJSONURL (node:internal/modules/package_json_reader:343:9)\n    at packageResolve (node:internal/modules/esm/resolve:751:25) {\n  code: 'ERR_MODULE_NOT_FOUND'\n}\n\nNode.js v26.13.0\n";
        assert_eq!(
            summary(node),
            "Error [ERR_MODULE_NOT_FOUND]: Cannot find package 'iii-sdk' imported from /w/index.mjs"
        );
        let python = "Traceback (most recent call last):\n  File \"/w/main.py\", line 2, in <module>\n    raise ValueError('bad')\nModuleNotFoundError: No module named 'iii'\n";
        assert_eq!(
            summary(python),
            "ModuleNotFoundError: No module named 'iii'"
        );
        assert_eq!(
            summary("starting\nDATABASE_URL is required\n\n"),
            "starting | DATABASE_URL is required"
        );
        assert_eq!(summary(""), "");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_that_exits_or_registers_nothing_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = tarball(&[("iii.worker.yaml", "name: w\n")]);
        let exited = capture(
            dir.path(),
            &bundle,
            "echo cannot find module iii-sdk >&2; exit 3",
            &dir.path().join(".iii"),
            FIRST,
        )
        .await
        .unwrap_err();
        assert!(exited.contains("exited"), "{exited}");
        assert!(exited.contains("cannot find module iii-sdk"), "{exited}");

        let silent = capture(
            dir.path(),
            &bundle,
            "sleep 30",
            &dir.path().join(".iii"),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(
            silent.contains("registered no function within 1 s"),
            "{silent}"
        );

        // 2 MB of logs first: a pipe nobody reads would stall the worker before it says this.
        let loud = capture(
            dir.path(),
            &bundle,
            "head -c 2000000 /dev/zero | tr '\\0' x >&2; echo >&2; echo 'Error: boom' >&2; exit 2",
            &dir.path().join(".iii"),
            Duration::from_secs(10),
        )
        .await
        .unwrap_err();
        assert!(
            loud.contains("exited") && loud.contains("Error: boom"),
            "{loud:.300}"
        );

        // The shell exits and leaves a child behind: its group is still stopped.
        let pid_file = dir.path().join("sleeper.pid");
        let orphan = capture(
            dir.path(),
            &bundle,
            &format!("sleep 300 & echo $! > {}; exit 3", pid_file.display()),
            &dir.path().join(".iii"),
            FIRST,
        )
        .await
        .unwrap_err();
        assert!(orphan.contains("exited"), "{orphan}");
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let alive = || nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
        for _ in 0..50 {
            if !alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!alive(), "the worker's child {pid} still runs");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_functions_a_worker_registers_are_read_with_their_details() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = tarball(&[("iii.worker.yaml", "name: w\n")]);
        // The worker is this test: the start command hands it the engine's address.
        let url_file = dir.path().join("url");
        let start = format!("echo \"$III_URL\" > {}; sleep 30", url_file.display());
        let work = dir.path().join(".iii");
        let reading = capture(dir.path(), &bundle, &start, &work, FIRST);
        let registering = async {
            let url = loop {
                match std::fs::read_to_string(&url_file) {
                    Ok(url) if url.ends_with('\n') => break url.trim().to_string(),
                    _ => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            };
            // Its own name: the reader, in this process too, has the default one.
            let worker = iii_sdk::register_worker(
                &url,
                iii_sdk::InitOptions {
                    metadata: Some(iii_sdk::runtime::WorkerMetadata {
                        name: "orders".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
            let create = worker.register_function(
                "orders::create",
                iii_sdk::RegisterFunction::new_async(|_: Value| async move {
                    Ok::<Value, iii_sdk::Error>(json!({}))
                })
                .description("Creates an order")
                .request_format(
                    json!({"type": "object", "properties": {"sku": {"type": "string"}}}),
                ),
            );
            (worker, create)
        };
        // A read that ends first (the engine did not start) says why instead of a wait forever.
        tokio::pin!(reading);
        let (worker, _create) = tokio::select! {
            read = &mut reading => panic!("the read ended before the worker registered: {read:?}"),
            registered = registering => registered,
        };
        let rows = reading.await.unwrap();
        worker.shutdown_async().await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["name"], "orders::create");
        assert_eq!(rows[0]["description"], "Creates an order");
        assert_eq!(
            rows[0]["request_schema"]["properties"]["sku"]["type"],
            "string"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_worker_runs_in_a_copy_of_the_bundle_with_its_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/iii-sdk")).unwrap();
        std::fs::write(dir.path().join("only-in-the-folder"), "").unwrap();
        let bundle = tarball(&[("index.mjs", "// the worker\n")]);
        let said = capture(
            dir.path(),
            &bundle,
            r#"touch written; echo "files: $(ls -A | tr '\n' ' ')deps: $(ls node_modules)" >&2; exit 1"#,
            &dir.path().join(".iii"),
            FIRST,
        )
        .await
        .unwrap_err();
        assert!(
            said.contains("files: .env index.mjs node_modules written deps: iii-sdk"),
            "{said}"
        );
        assert!(
            !dir.path().join("written").exists(),
            "the folder was written to"
        );
        assert!(
            !dir.path().join(".iii/functions").exists(),
            "the copy was left"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_worker_sees_only_iii_url_and_what_finds_its_runtime() {
        // SAFETY: tests in this module don't read the variable concurrently.
        unsafe { std::env::set_var("III_BUILD_FUNCTIONS_SECRET", "x") };
        let dir = tempfile::tempdir().unwrap();
        let bundle = tarball(&[("iii.worker.yaml", "name: w\n")]);
        let error = capture(
            dir.path(),
            &bundle,
            r#"echo "secret=${III_BUILD_FUNCTIONS_SECRET:-none} url=${III_URL%%:*}" >&2; exit 1"#,
            &dir.path().join(".iii"),
            FIRST,
        )
        .await
        .unwrap_err();
        assert!(error.contains("secret=none url=ws"), "{error}");
    }
}
