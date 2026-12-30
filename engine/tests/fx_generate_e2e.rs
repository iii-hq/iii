// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The end to end of `fx::generate`: two JavaScript workers of one project call
//! `state` through the one library `worker-clients`.
//!
//! The project is `crates/iii-compose/tests/fx/generate-e2e/project`. `orders-a`
//! (TypeScript) writes with `state.set(..)`, `orders-b` (JavaScript) reads with
//! `withClient(iii).state.get(..)`, and `state` is the `path://` source of
//! iii-hq/workers. Each test copies the project into a new folder and runs it
//! with its own HOME, engine port and compose daemon of this build:
//!
//! 1. the project, `state` built, the Node SDK of this tree packed;
//! 2. `iii call fx::generate target=javascript worker=state`, twice: the same bytes;
//! 3. the library in each worker with pnpm; `tsc` passes; a wrong field fails;
//! 4. the workers on the host: `orders-b::run` reads what `orders-a::run` wrote;
//! 5. the same with the two workers in VMs;
//! 6. `iii call fx::check path=./workers/orders-a`: `state.set(..)` is a call to
//!    `state::set`, and `interface.json` has the `from` items of `state`.
//!
//! - `the_library_serves_two_workers_on_the_host`: steps 1 to 4. It says SKIP and
//!   passes when `III_FX_E2E_WORKERS`, `node`, `pnpm` or `cargo` is not there, but
//!   fails when `III_FX_E2E_REQUIRED=1` (CI).
//! - `the_library_serves_two_workers_in_vms`: steps 1 to 6. Ignored: it boots
//!   microVMs (KVM or HVF).
//!
//! - `III_FX_E2E_WORKERS`: a checkout of iii-hq/workers at `feat/effects`. The
//!   test copies `state` and `crates`, and writes nothing there.
//! - `III_E2E_SANDBOX_LIBKRUN` (VM test): a `sandbox-libkrun` binary that mounts
//!   `/worker-clients`, as in `compose_sandbox_e2e`. `fx::check` uses it too.
//! - `III_FX_SANDBOX_HOME` (VM test): as for `fx::check`.
//! - `III_FX_E2E_REQUIRED=1`: a missing input fails the host test.
//! - `III_FX_E2E_KEEP=1`: keep the folder of the run.
//!
//! The steps need the network (pnpm), and `pnpm install` at the root of this
//! repository (the build of the Node SDK). See the README of the project folder.
//! `III_FX_E2E_WORKERS=<workers> cargo test -p iii --test fx_generate_e2e -- --nocapture`
#![cfg(unix)]

// The end to end of the `fn` step: in this binary, as CI runs it with Node and
// the Node SDK.
mod fx_fn_e2e;
// The end to end of trust: the source of a worker gives the ceiling of its
// grades. In this binary for the same reason.
mod fx_trust_e2e;
// The end to end of a test version of a worker: only an exact pin gets it, and
// the library has its effects. It uses the stub registry of `fx_trust_e2e`.
mod fx_test_version_e2e;

use std::ffi::OsString;
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const IIIBIN: &str = env!("CARGO_BIN_EXE_iii");
const WORKERS_ENV: &str = "III_FX_E2E_WORKERS";
const ADAPTER_ENV: &str = "III_E2E_SANDBOX_LIBKRUN";
const KEEP_ENV: &str = "III_FX_E2E_KEEP";
const REQUIRED_ENV: &str = "III_FX_E2E_REQUIRED";
/// The files that `fx::generate` writes for `state`, from the compose folder.
const LIBRARY: [&str; 6] = [
    "worker-clients/javascript/client.js",
    "worker-clients/javascript/index.d.ts",
    "worker-clients/javascript/index.js",
    "worker-clients/javascript/package.json",
    "worker-clients/javascript/state.d.ts",
    "worker-clients/javascript/state.js",
];
/// The install line of the result, the same for both workers.
const INSTALL: &str = "npm install ../../worker-clients/javascript";
const WORKERS: [&str; 2] = ["orders-a", "orders-b"];
/// The UI files that the build of `state` embeds. The test does not build the UI.
const STATE_UI: [&str; 2] = ["page.js", "styles.css"];
/// The native app files that the build of `state` embeds, with their stand-ins.
/// Not empty: the worker refuses an empty bundle and reads the widgets as a JSON array.
const STATE_NATIVE_UI: [(&str, &str); 2] = [
    ("native.js", "/* fx e2e: a stand-in */\n"),
    ("native.widgets.json", "[]\n"),
];
const UP: Duration = Duration::from_secs(60);
const CALL: Duration = Duration::from_secs(60);
const HOST_UP: Duration = Duration::from_secs(5 * 60);
const VM_UP: Duration = Duration::from_secs(20 * 60);
const CHECK_TIMEOUT_MS: &str = "3600000";

/// A child in its own process group. The group stops on drop.
struct Process(Child);

impl Process {
    fn start(command: &mut Command, dir: &Path, log: &Path) -> Process {
        let out = std::fs::File::create(log).expect("a log");
        let err = out.try_clone().expect("a log");
        let child = command
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .process_group(0)
            .spawn()
            .expect("spawn iii");
        Process(child)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let group = -(self.0.id() as i32);
        // SAFETY: a plain signal to the group of a child of this test.
        unsafe { libc::kill(group, libc::SIGTERM) };
        let end = Instant::now() + Duration::from_secs(30);
        while Instant::now() < end {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // SAFETY: as above; the group may be gone already.
        unsafe { libc::kill(group, libc::SIGKILL) };
        let _ = self.0.wait();
    }
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the repository")
        .to_path_buf()
}

fn free_port() -> u16 {
    let probe = TcpListener::bind("127.0.0.1:0").expect("bind");
    probe.local_addr().expect("addr").port()
}

fn wait_for(what: &str, log: &Path, timeout: Duration, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let text = std::fs::read_to_string(log).unwrap_or_default();
    panic!(
        "{what} is not up in {} s. {}:\n{text}",
        timeout.as_secs(),
        log.display()
    );
}

/// Runs `command`; its output, or a panic that shows it.
fn run(command: &mut Command, what: &str) -> Output {
    let output = command
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("{what}: {error}"));
    assert!(
        output.status.success(),
        "{what} failed ({}):\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn tool_runs(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success())
}

/// The workers checkout, or what the host steps need and do not have.
fn needs() -> Result<PathBuf, String> {
    let workers = std::env::var_os(WORKERS_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            format!("{WORKERS_ENV} is not set: give a checkout of iii-hq/workers at feat/effects")
        })?;
    if !workers.join("state/iii.worker.yaml").is_file() {
        return Err(format!(
            "{WORKERS_ENV}={}: there is no state/iii.worker.yaml",
            workers.display()
        ));
    }
    for tool in ["node", "pnpm", "cargo"] {
        if !tool_runs(tool) {
            return Err(format!("`{tool}` is not in PATH"));
        }
    }
    std::fs::canonicalize(&workers).map_err(|error| format!("{}: {error}", workers.display()))
}

/// Copies a folder, but `target`, `node_modules` and `.git`.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap_or_else(|error| panic!("{}: {error}", to.display()));
    for entry in
        std::fs::read_dir(from).unwrap_or_else(|error| panic!("{}: {error}", from.display()))
    {
        let entry = entry.expect("an entry");
        let name = entry.file_name();
        if ["target", "node_modules", ".git"]
            .iter()
            .any(|skip| name == *skip)
        {
            continue;
        }
        let kind = entry.file_type().expect("a file type");
        let path = entry.path();
        if kind.is_dir() {
            copy_tree(&path, &to.join(&name));
        } else {
            std::fs::copy(&path, to.join(&name))
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        }
    }
}

/// `state` and the shared crates, copied to `<to>/workers`, and built. Its
/// program is `<state>/state`, the start of the compose file and of the check.
/// Returns the `state` folder.
fn build_state(workers: &Path, to: &Path) -> PathBuf {
    let copy = to.join("workers");
    copy_tree(&workers.join("state"), &copy.join("state"));
    copy_tree(&workers.join("crates"), &copy.join("crates"));
    // The check gives the build the shared crates only from the repository of the worker.
    std::fs::create_dir(copy.join(".git")).expect(".git");
    let toolchain = workers.join("rust-toolchain.toml");
    if toolchain.is_file() {
        std::fs::copy(&toolchain, copy.join("rust-toolchain.toml")).expect("rust-toolchain.toml");
    }
    let state = copy.join("state");
    let dist = state.join("ui/dist");
    std::fs::create_dir_all(&dist).expect("ui/dist");
    for asset in STATE_UI {
        if !dist.join(asset).exists() {
            std::fs::write(dist.join(asset), "").expect("a UI file");
        }
    }
    let native = state.join("native-ui/dist");
    std::fs::create_dir_all(&native).expect("native-ui/dist");
    for (asset, stand_in) in STATE_NATIVE_UI {
        let empty = std::fs::metadata(native.join(asset)).map_or(true, |meta| meta.len() == 0);
        if empty {
            std::fs::write(native.join(asset), stand_in).expect("a native UI file");
        }
    }
    // One cache for each workers checkout, kept between runs. Cargo reads the
    // sources that a build recorded; runs of one checkout copy the same
    // sources, and runs of two checkouts must not share a build.
    let checkout = workers.canonicalize().expect("the workers checkout");
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&checkout, &mut hasher);
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "fx-generate-e2e-cargo-{:016x}",
        std::hash::Hasher::finish(&hasher)
    ));
    let began = Instant::now();
    run(
        Command::new("cargo")
            .args(["build", "--locked", "--bin", "state"])
            .current_dir(&state)
            .env("SKIP_UI_BUILD", "1")
            .env("CARGO_TARGET_DIR", cache.join("target"))
            .env("CARGO_BUILD_BUILD_DIR", cache.join("build"))
            // The toolchain of the workers checkout, not of this build.
            .env_remove("RUSTUP_TOOLCHAIN")
            .stderr(Stdio::inherit()),
        "the build of state",
    );
    std::fs::copy(cache.join("target/debug/state"), state.join("state")).expect("the program");
    eprintln!("step 1: state built in {} s", began.elapsed().as_secs());
    state
}

/// Builds the Node SDK of this tree, once for the tests of this binary: they
/// read its `dist` at the same time.
fn build_sdk() {
    static BUILT: std::sync::Once = std::sync::Once::new();
    BUILT.call_once(|| {
        run(
            Command::new("pnpm")
                .args(["--filter", "iii-sdk...", "run", "build"])
                .current_dir(repository()),
            "the build of the Node SDK (run `pnpm install` at the root of the repository first)",
        );
    });
}

/// The Node SDK of this tree, packed as the demo packs it, in `<to>/sdk`.
fn pack_sdk(to: &Path) -> PathBuf {
    let out = to.join("sdk");
    std::fs::create_dir_all(&out).expect("sdk folder");
    let repository = repository();
    build_sdk();
    run(
        Command::new("pnpm")
            .arg("pack")
            .arg("--pack-destination")
            .arg(&out)
            .current_dir(repository.join("sdk/packages/node/iii")),
        "pnpm pack of the Node SDK",
    );
    std::fs::read_dir(&out)
        .expect("sdk folder")
        .map(|entry| entry.expect("an entry").path())
        .find(|path| path.extension().is_some_and(|ext| ext == "tgz"))
        .expect("the packed SDK")
}

/// The JSON that `iii call` printed. It prints nothing for `null`.
fn json_of(output: &Output, what: &str) -> Value {
    if output.stdout.trim_ascii().is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{what}: no JSON ({error}):\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// The folder of a run, in the target folder. With `III_FX_E2E_KEEP=1` it stays.
fn run_folder(prefix: &str) -> (PathBuf, Option<tempfile::TempDir>) {
    let folder = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("a folder");
    let root = folder.path().to_path_buf();
    if std::env::var_os(KEEP_ENV).is_some_and(|value| value == "1") {
        eprintln!("the run stays in {}", root.display());
        drop(folder.keep());
        return (root, None);
    }
    (root, Some(folder))
}

/// The program of `node`, not a shim: a shim reads the HOME of the run.
fn node() -> PathBuf {
    let node = run(
        Command::new("node").args(["-p", "process.execPath"]),
        "node",
    );
    PathBuf::from(String::from_utf8_lossy(&node.stdout).trim())
}

/// `PATH`, with the folder of [`node`] first.
fn path_with_node() -> OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let node = node().parent().map(Path::to_path_buf);
    std::env::join_paths(node.into_iter().chain(std::env::split_paths(&path))).expect("PATH")
}

/// Starts an engine in `<root>/engine`, with its log in `logs`. Returns it and its address.
fn start_engine(root: &Path, logs: &Path, env: &[(&'static str, OsString)]) -> (Process, String) {
    let dir = root.join("engine");
    std::fs::create_dir_all(logs).expect("logs");
    std::fs::create_dir_all(&dir).expect("engine folder");
    let port = free_port();
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "workers:\n  - name: iii-worker-manager\n    config:\n      host: 127.0.0.1\n      port: {port}\n"
        ),
    )
    .expect("engine config");
    let log = logs.join("engine.log");
    let engine = Process::start(
        iii(env).args(["-c", "config.yaml", "--no-update-check"]),
        &dir,
        &log,
    );
    wait_for("the engine", &log, UP, || {
        TcpStream::connect(("127.0.0.1", port)).is_ok()
    });
    (engine, format!("ws://127.0.0.1:{port}"))
}

/// `iii call` of `function` with `input`, from `dir`: its JSON, or the error text.
fn call(
    env: &[(&'static str, OsString)],
    url: &str,
    dir: &Path,
    function: &str,
    input: &Value,
    more: &[&str],
) -> Result<Value, String> {
    let output = iii(env)
        .args(["call", function, "--engine", url])
        .args(["--timeout-ms", &CALL.as_millis().to_string()])
        .args(["--json", &input.to_string()])
        .args(more)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("iii call {function}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "iii call {function} {input} ({}):\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(json_of(&output, function))
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("a list: {value}"))
        .iter()
        .map(|item| item.as_str().expect("a string").to_string())
        .collect()
}

/// One run of the project: its folder, an engine and a bare compose daemon in the
/// project folder. The fields drop in order: the daemon stops its workers, then
/// the engine stops, then the folder goes.
struct Project {
    _daemon: Process,
    _engine: Process,
    url: String,
    dir: PathBuf,
    logs: PathBuf,
    env: Vec<(&'static str, OsString)>,
    _folder: Option<tempfile::TempDir>,
}

impl Project {
    /// Step 1.
    fn new(workers: &Path, adapter: Option<&Path>) -> Project {
        let (root, folder) = run_folder("fx-generate-e2e-");

        let dir = root.join("project");
        copy_tree(
            &repository().join("crates/iii-compose/tests/fx/generate-e2e/project"),
            &dir,
        );
        let state = build_state(workers, &root);
        let sdk = pack_sdk(&root);
        for worker in WORKERS {
            let vendor = dir.join("workers").join(worker).join("vendor");
            std::fs::create_dir_all(&vendor).expect("vendor");
            std::fs::copy(&sdk, vendor.join("iii-sdk.tgz")).expect("the SDK");
        }
        eprintln!(
            "step 1: the project in {}, state in {}, the SDK {}",
            dir.display(),
            state.display(),
            sdk.file_name().unwrap_or_default().to_string_lossy()
        );

        // The engine, the daemon and each `iii call` keep their files in their
        // own HOME. The workers that compose starts get that HOME too, so the
        // tools they and the check run come from the real one.
        let real_home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        let home = root.join("home");
        std::fs::create_dir_all(&home).expect("home");
        let mut env: Vec<(&'static str, OsString)> = vec![
            ("HOME", home.into_os_string()),
            ("PATH", path_with_node()),
            (
                "CARGO_HOME",
                std::env::var_os("CARGO_HOME").unwrap_or_else(|| real_home.join(".cargo").into()),
            ),
            (
                "RUSTUP_HOME",
                std::env::var_os("RUSTUP_HOME").unwrap_or_else(|| real_home.join(".rustup").into()),
            ),
            ("STATE_DIR", state.into_os_string()),
            // The two compose files share the project folder. Their state in
            // `.iii/compose/<namespace>` would clash; this root keeps one per file.
            (
                "III_COMPOSE_STATE_DIR",
                root.join("compose-state").into_os_string(),
            ),
            ("SKIP_UI_BUILD", "1".into()),
            ("III_TELEMETRY_ENABLED", "false".into()),
            ("NO_COLOR", "1".into()),
        ];
        if let Some(adapter) = adapter {
            env.push(("III_FX_SANDBOX_ADAPTER", adapter.as_os_str().to_owned()));
        }

        let logs = root.join("logs");
        let (engine, url) = start_engine(&root, &logs, &env);
        let daemon_log = logs.join("daemon.log");
        let daemon = Process::start(
            iii(&env).args(["compose", "--engine", &url]),
            &dir,
            &daemon_log,
        );
        let project = Project {
            _daemon: daemon,
            _engine: engine,
            url,
            dir,
            logs,
            env,
            _folder: folder,
        };
        wait_for("fx::generate", &daemon_log, UP, || {
            project.functions().contains(&"fx::generate".to_string())
        });
        project
    }

    /// `iii call` from the project folder, as a person runs it there.
    fn call(&self, function: &str, args: &[&str], timeout: Duration) -> Output {
        let mut command = iii(&self.env);
        command
            .args(["call", function, "--engine", &self.url])
            .args(["--timeout-ms", &timeout.as_millis().to_string()])
            .args(args)
            .current_dir(&self.dir);
        if function.starts_with("compose::") {
            command.arg("--no-follow");
        }
        run(
            &mut command,
            &format!("iii call {function} {}", args.join(" ")),
        )
    }

    fn call_json(&self, function: &str, args: &[&str], timeout: Duration) -> Value {
        json_of(&self.call(function, args, timeout), function)
    }

    fn functions(&self) -> Vec<String> {
        let output = iii(&self.env)
            .args(["call", "engine::functions::list", "--engine", &self.url])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(output) = output else {
            return Vec::new();
        };
        let Ok(list) = serde_json::from_slice::<Value>(&output.stdout) else {
            return Vec::new();
        };
        let mut ids = Vec::new();
        collect_ids(&list, &mut ids);
        ids
    }

    /// `compose::up` of `file`, then a wait for the functions of both workers.
    fn up(&self, file: &str, timeout: Duration) {
        let began = Instant::now();
        let answer = self.call_json("compose::up", &[&format!("file={file}")], timeout);
        eprintln!("compose::up file={file}: {answer}");
        let daemon_log = self.logs.join("daemon.log");
        wait_for(
            "orders-a::run and orders-b::run",
            &daemon_log,
            timeout,
            || {
                let ids = self.functions();
                WORKERS
                    .iter()
                    .all(|worker| ids.contains(&format!("{worker}::run")))
            },
        );
        eprintln!("{file}: up in {} s", began.elapsed().as_secs());
    }

    fn down(&self, file: &str) {
        self.call("compose::down", &[&format!("file={file}")], HOST_UP);
    }

    fn status(&self, file: &str) -> Value {
        self.call_json("compose::status", &[&format!("file={file}")], CALL)
    }

    fn worker(&self, name: &str) -> PathBuf {
        self.dir.join("workers").join(name)
    }
}

/// `iii` with the environment of the run, never the operator's engine or state.
fn iii(env: &[(&'static str, OsString)]) -> Command {
    let mut command = Command::new(IIIBIN);
    command
        .env_remove("III_URL")
        .env_remove("III_NAMESPACE")
        .env_remove("III_COMPOSE_NAMESPACE")
        .env_remove("III_COMPOSE_STATE_DIR")
        .env_remove("CLICOLOR_FORCE")
        .envs(env.iter().map(|(key, value)| (*key, value)));
    command
}

/// Each `function_id` or `id` string of the list of `engine::functions::list`.
fn collect_ids(value: &Value, ids: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                if (key == "function_id" || key == "id")
                    && let Some(id) = item.as_str()
                {
                    ids.push(id.to_string());
                }
                collect_ids(item, ids);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect_ids(item, ids)),
        _ => {}
    }
}

/// Step 2: the library of `state`; a second call gives the same bytes. Returns
/// the install items of the result.
fn generate(project: &Project) -> Vec<Value> {
    let first = project.call_json("fx::generate", &["target=javascript", "worker=state"], CALL);
    let mut written = strings(&first["written"]);
    written.sort();
    assert_eq!(written, LIBRARY, "the files of the library: {first}");
    // The `source` of a worker now has its settings, as `ui/package.json`. Only this version of iii
    // can write `state/interface.json` of iii-hq/workers with them, so the file there can be older.
    let older = "../workers/state/interface.json is older than the source of `state`. \
                 `iii call fx::check path=../workers/state` writes it again.";
    let mut warnings = strings(&first["warnings"]);
    if let Some(at) = warnings.iter().position(|warning| warning == older) {
        warnings.remove(at);
    }
    assert_eq!(warnings, Vec::<String>::new(), "{first}");
    assert_eq!(first["workers"], json!(["state"]), "{first}");
    let installs = first["installs"].as_array().expect("installs").clone();
    let mut seen: Vec<(String, String, String)> = installs
        .iter()
        .map(|item| {
            (
                item["worker"].as_str().expect("worker").to_string(),
                item["folder"].as_str().expect("folder").to_string(),
                item["command"].as_str().expect("command").to_string(),
            )
        })
        .collect();
    seen.sort();
    let want: Vec<(String, String, String)> = WORKERS
        .iter()
        .map(|worker| {
            (
                worker.to_string(),
                format!("workers/{worker}"),
                INSTALL.to_string(),
            )
        })
        .collect();
    assert_eq!(seen, want, "the install lines: {first}");
    eprintln!(
        "step 2: fx::generate wrote {} files: {}",
        written.len(),
        written.join(", ")
    );
    for (worker, folder, command) in &seen {
        eprintln!("step 2: install of {worker} in {folder}: {command}");
    }

    let bytes = |project: &Project| -> Vec<Vec<u8>> {
        LIBRARY
            .iter()
            .map(|file| std::fs::read(project.dir.join(file)).expect("a library file"))
            .collect()
    };
    let before = bytes(project);
    let second = project.call_json("fx::generate", &["target=javascript", "worker=state"], CALL);
    assert_eq!(second["written"], json!([]), "the second call: {second}");
    assert_eq!(second["removed"], json!([]), "the second call: {second}");
    assert!(
        bytes(project) == before,
        "the second call changed the library"
    );
    eprintln!(
        "step 2: the second call wrote nothing; the {} files have the same bytes",
        LIBRARY.len()
    );
    installs
}

/// Step 3: the library in each worker, with pnpm in place of the npm line of the
/// result; `tsc` on `orders-a`, and a wrong field that does not compile.
fn install(project: &Project, installs: &[Value]) {
    for item in installs {
        let folder = project.dir.join(item["folder"].as_str().expect("folder"));
        let command = item["command"].as_str().expect("command");
        let library = command
            .strip_prefix("npm install ")
            .unwrap_or_else(|| panic!("an npm install line: {command}"));
        // `--ignore-workspace`: a run folder in the target of this repository
        // is below its pnpm workspace.
        run(
            Command::new("pnpm")
                .args(["add", "--ignore-workspace", library])
                .current_dir(&folder),
            &format!("pnpm add {library} in {}", folder.display()),
        );
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(folder.join("package.json")).expect("package.json"),
        )
        .expect("package.json is JSON");
        let dependency = &manifest["dependencies"]["worker-clients"];
        assert_eq!(dependency, &json!(format!("link:{library}")), "{manifest}");
        eprintln!(
            "step 3: pnpm add --ignore-workspace {library} in {}: \"worker-clients\": {dependency}",
            item["folder"].as_str().unwrap_or_default()
        );
    }

    let orders_a = project.worker("orders-a");
    let tsc = orders_a.join("node_modules/.bin/tsc");
    run(
        Command::new(&tsc)
            .args(["-p", "tsconfig.json"])
            .current_dir(&orders_a),
        "tsc -p tsconfig.json in orders-a",
    );
    eprintln!("step 3: orders-a: tsc -p tsconfig.json passes");
    let wrong = Command::new(&tsc)
        .args(["-p", "tsconfig.wrong.json"])
        .current_dir(&orders_a)
        .stdin(Stdio::null())
        .output()
        .expect("tsc runs");
    let said = String::from_utf8_lossy(&wrong.stdout);
    assert!(!wrong.status.success(), "wrong.ts compiles:\n{said}");
    assert!(
        said.contains("'valeu' does not exist in type 'StateSetInput'"),
        "tsc gives another error:\n{said}"
    );
    // Indented: the tsc problem matcher of `actions/setup-node` reads a line
    // that starts with `file(line,col): error TS…` as an error of the run.
    eprintln!("step 3: orders-a: tsc -p tsconfig.wrong.json fails, as it must:");
    for line in said.trim().lines() {
        eprintln!("    {line}");
    }
}

/// What `orders-a::run` writes and `orders-b::run` reads for `order`.
fn write_and_read(project: &Project, order: &str, total: u64) -> (Value, Value) {
    let input = json!({ "order": order, "total": total }).to_string();
    let written = project.call_json("orders-a::run", &["--json", &input], CALL);
    let input = json!({ "order": order }).to_string();
    let read = project.call_json("orders-b::run", &["--json", &input], CALL);
    (written, read)
}

/// Step 4: both workers on the host. Returns what they gave.
fn on_the_host(project: &Project) -> (Value, Value) {
    project.up("worker-compose.yaml", HOST_UP);
    let (written, read) = write_and_read(project, "o-1", 3);
    eprintln!("step 4: orders-a::run {{\"order\":\"o-1\",\"total\":3}} -> {written}");
    eprintln!("step 4: orders-b::run {{\"order\":\"o-1\"}} -> {read}");
    assert_eq!(written, json!({ "total": 3 }));
    assert_eq!(read, written, "orders-b reads what orders-a wrote");
    project.down("worker-compose.yaml");
    (written, read)
}

#[test]
fn the_library_serves_two_workers_on_the_host() {
    let workers = match needs() {
        Ok(workers) => workers,
        Err(why) if std::env::var_os(REQUIRED_ENV).is_some_and(|value| value == "1") => {
            panic!("{REQUIRED_ENV}=1, but {why}")
        }
        Err(why) => {
            eprintln!("SKIP the_library_serves_two_workers_on_the_host: {why}");
            return;
        }
    };
    let project = Project::new(&workers, None);
    let installs = generate(&project);
    install(&project, &installs);
    on_the_host(&project);
}

#[test]
#[ignore = "boots microVMs: needs KVM or HVF, III_FX_E2E_WORKERS and III_E2E_SANDBOX_LIBKRUN"]
fn the_library_serves_two_workers_in_vms() {
    let workers = needs().unwrap_or_else(|why| panic!("{why}"));
    let adapter = std::env::var_os(ADAPTER_ENV)
        .filter(|value| !value.is_empty())
        .map(|value| {
            std::fs::canonicalize(&value).unwrap_or_else(|error| {
                panic!("{ADAPTER_ENV}={}: {error}", value.to_string_lossy())
            })
        })
        .unwrap_or_else(|| {
            panic!("set {ADAPTER_ENV} to a sandbox-libkrun with the /worker-clients mount")
        });
    let project = Project::new(&workers, Some(&adapter));
    let installs = generate(&project);
    install(&project, &installs);
    let host = on_the_host(&project);

    // Step 5: the same project with the two workers in VMs, on a local adapter.
    let manifest = project.dir.join("adapter");
    std::fs::create_dir_all(&manifest).expect("adapter folder");
    std::fs::write(
        manifest.join("iii.worker.yaml"),
        format!(
            "name: sandbox-libkrun\nscripts:\n  start: exec '{}'\n",
            adapter.display()
        ),
    )
    .expect("the adapter manifest");
    let file = "worker-compose.vm.yaml";
    project.up(file, VM_UP);
    let status = project.status(file);
    for worker in WORKERS {
        let container = status["containers"]
            .as_array()
            .and_then(|all| all.iter().find(|c| c["container"] == worker))
            .unwrap_or_else(|| panic!("{worker} in compose::status: {status}"));
        // The process of a VM container is the call that stays with its VM.
        let pid = container["pid"]
            .as_u64()
            .unwrap_or_else(|| panic!("no pid: {container}"));
        let args = run(
            Command::new("ps").args(["-o", "args=", "-p", &pid.to_string()]),
            "ps",
        );
        let args = String::from_utf8_lossy(&args.stdout).trim().to_string();
        assert!(
            args.contains("sandbox::start"),
            "{worker} is not in a VM: {args}"
        );
        eprintln!("step 5: {worker} runs in a VM: pid {pid}: {args}");
    }
    let (written, read) = write_and_read(&project, "o-2", 5);
    eprintln!("step 5: orders-a::run {{\"order\":\"o-2\",\"total\":5}} in a VM -> {written}");
    eprintln!("step 5: orders-b::run {{\"order\":\"o-2\"}} in a VM -> {read}");
    assert_eq!(written, json!({ "total": 5 }));
    assert_eq!(read, written, "orders-b reads what orders-a wrote");
    // The value that the workers wrote on the host, read in the VM.
    let input = json!({ "order": "o-1" }).to_string();
    let earlier = project.call_json("orders-b::run", &["--json", &input], CALL);
    eprintln!("step 5: orders-b::run {{\"order\":\"o-1\"}} in a VM -> {earlier}");
    assert_eq!(earlier, host.1, "the VM reads what the host run wrote");
    project.down(file);

    // Step 6: the check of orders-a, with the compose file of the host run.
    let began = Instant::now();
    let mut call = iii(&project.env);
    call.args([
        "call",
        "fx::check",
        "--engine",
        &project.url,
        "--print-result",
    ])
    .args(["--timeout-ms", CHECK_TIMEOUT_MS, "path=./workers/orders-a"])
    .current_dir(&project.dir)
    .stderr(Stdio::inherit());
    let result = json_of(
        &run(&mut call, "fx::check path=./workers/orders-a"),
        "fx::check",
    );
    eprintln!("step 6: fx::check took {} s", began.elapsed().as_secs());
    eprintln!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "errors": result["errors"],
            "functions": result["functions"],
            "warnings": result["warnings"],
            "list": result["list"]["functions"]["orders-a::run"],
        }))
        .unwrap_or_default()
    );
    assert_eq!(result["errors"], json!([]), "{result}");
    let effects = result["list"]["functions"]["orders-a::run"]["effects"]
        .as_array()
        .unwrap_or_else(|| panic!("the list of orders-a::run: {result}"));
    let call = effects
        .iter()
        .find(|effect| effect["kind"] == "call" && effect["function"] == "state::set")
        .unwrap_or_else(|| panic!("no call of state::set in the list: {effects:?}"));
    let at = call["at"].as_str().unwrap_or_default();
    assert!(
        at.starts_with("worker.ts:"),
        "the scan did not find the call `state.set(..)` (at: {at:?}): {call}"
    );
    eprintln!("step 6: the list of orders-a::run: {call}");

    let interface: Value = serde_json::from_slice(
        &std::fs::read(project.worker("orders-a").join("interface.json")).expect("interface.json"),
    )
    .expect("interface.json is JSON");
    let function = interface["functions"]
        .as_array()
        .and_then(|all| all.iter().find(|f| f["id"] == "orders-a::run"))
        .unwrap_or_else(|| panic!("orders-a::run in interface.json: {interface}"));
    let effects = function["effects"].as_array().expect("effects");
    let inherited: Vec<&Value> = effects
        .iter()
        .filter(|effect| effect["from"]["function"] == "state::set")
        .collect();
    assert!(
        effects
            .iter()
            .any(|effect| effect["kind"] == "call" && effect["function"] == "state::set"),
        "no call item of state::set: {function}"
    );
    assert!(!inherited.is_empty(), "no item from state::set: {function}");
    for effect in inherited {
        eprintln!("step 6: interface.json of orders-a, orders-a::run: {effect}");
    }
}
