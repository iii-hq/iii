// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The live proof of `fx::check`, as an operator runs it: an engine and a bare
//! compose daemon of this build, then `iii call fx::check path=<worker>`. The
//! check must write the bytes that the worker's `interface.json` has now. The
//! test puts the bytes back at its end, whatever the check wrote.
//!
//! Ignored: it needs KVM (or HVF), a `sandbox-libkrun` with `network.policy`,
//! the network, and `go` for a Go worker of the run. Rust builds run in the
//! builder VM, and a Rust worker under test reads its coverage in its own VM:
//! the host needs no Rust tool. `SKIP_UI_BUILD=1` reaches the build of
//! `state`, which then needs its `ui/dist/page.js` and `ui/dist/styles.css`
//! (empty files do).
//!
//! - `III_FX_E2E_WORKER`: the worker folder, such as `<workers>/state`.
//! - `III_FX_E2E_COMPOSE`: the compose file of the run, given as `file`.
//!   Default: none, the worker runs alone. For `state`: the demo project
//!   with `state` as a `path://` worker, as its fixture was made
//!   (`crates/iii-compose/tests/fx/README.md`).
//! - `III_FX_E2E_SANDBOX`: `vm` or `jail`, given as `sandbox`, and the
//!   `boundary` the result must name. Default: none (`auto`).
//! - `III_FX_SANDBOX_ADAPTER`, `III_FX_SANDBOX_HOME`: as for `fx::check`.
//!
//! Run it with HOME set to a scratch folder: the engine and the daemon keep
//! their files and packages in its `.iii`.
//! `cargo test -p iii --test fx_check_e2e -- --ignored --nocapture`
//!
//! The second test runs `verify=true`: once with `full=true` (the cases run),
//! once with the relink (no worker runs). Each must find the bytes of the file.
#![cfg(unix)]

use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;

const IIIBIN: &str = env!("CARGO_BIN_EXE_iii");
const UP: Duration = Duration::from_secs(60);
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
        let end = Instant::now() + Duration::from_secs(15);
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

/// The tests of this file check the same worker folder: one at a time, from
/// before the first read of its `interface.json` to after its bytes are back.
static WORKER: Mutex<()> = Mutex::new(());

/// The folder of the worker, for this test only. A test that panicked
/// put its bytes back before it let go.
fn worker_lock() -> MutexGuard<'static, ()> {
    WORKER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The bytes of a file, put back on drop.
struct Restore {
    file: PathBuf,
    bytes: Option<Vec<u8>>,
}

impl Drop for Restore {
    fn drop(&mut self) {
        let now = std::fs::read(&self.file).ok();
        if now == self.bytes {
            return;
        }
        match &self.bytes {
            Some(bytes) => std::fs::write(&self.file, bytes).expect("put the file back"),
            None => std::fs::remove_file(&self.file).expect("remove the new file"),
        }
    }
}

fn free_port() -> u16 {
    let probe = TcpListener::bind("127.0.0.1:0").expect("bind");
    probe.local_addr().expect("addr").port()
}

fn wait_for(what: &str, log: &Path, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + UP;
    while Instant::now() < end {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let text = std::fs::read_to_string(log).unwrap_or_default();
    panic!("{what} is not up in {} s:\n{text}", UP.as_secs());
}

fn has_check(engine: &str) -> bool {
    Command::new(IIIBIN)
        .args(["call", "engine::functions::list", "--engine", engine])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("\"fx::check\""))
}

/// An engine and a bare compose daemon of this build, with `fx::check`.
struct Daemon {
    url: String,
    dir: PathBuf,
    _daemon: Process,
    _engine: Process,
    _temp: tempfile::TempDir,
}

impl Daemon {
    fn start() -> Daemon {
        let temp = tempfile::tempdir().expect("a temp folder");
        let (engine_dir, daemon_dir) = (temp.path().join("engine"), temp.path().join("daemon"));
        std::fs::create_dir_all(&engine_dir).expect("engine folder");
        std::fs::create_dir_all(&daemon_dir).expect("daemon folder");
        let port = free_port();
        let url = format!("ws://127.0.0.1:{port}");
        std::fs::write(
            engine_dir.join("config.yaml"),
            format!(
                "workers:\n  - name: iii-worker-manager\n    config:\n      host: 127.0.0.1\n      port: {port}\n"
            ),
        )
        .expect("engine config");

        let engine_log = temp.path().join("engine.log");
        let engine = Process::start(
            Command::new(IIIBIN).args(["-c", "config.yaml", "--no-update-check"]),
            &engine_dir,
            &engine_log,
        );
        wait_for("the engine", &engine_log, || {
            TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
        let daemon_log = temp.path().join("daemon.log");
        let daemon = Process::start(
            Command::new(IIIBIN).args(["compose", "--engine", &url]),
            &daemon_dir,
            &daemon_log,
        );
        wait_for("fx::check", &daemon_log, || has_check(&url));
        Daemon {
            url,
            dir: daemon_dir,
            _daemon: daemon,
            _engine: engine,
            _temp: temp,
        }
    }

    /// `iii call fx::check path=<worker>` with `file=<compose>` and `more`:
    /// its result, or a panic with its output.
    fn check(&self, worker: &Path, compose: Option<&Path>, more: &[&str]) -> Value {
        let mut call = Command::new(IIIBIN);
        call.args(["call", "fx::check", "--engine", &self.url, "--print-result"])
            .args(["--timeout-ms", CHECK_TIMEOUT_MS])
            .arg(format!("path={}", worker.display()))
            .args(more);
        if let Some(file) = compose {
            call.arg(format!("file={}", file.display()));
        }
        if let Some(sandbox) = sandbox() {
            call.arg(format!("sandbox={sandbox}"));
        }
        let began = Instant::now();
        let out = call
            .current_dir(&self.dir)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .expect("iii call");
        eprintln!(
            "fx::check {} took {} s",
            more.join(" "),
            began.elapsed().as_secs()
        );
        assert!(
            out.status.success(),
            "fx::check {} failed ({}): {}",
            more.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stdout)
        );
        let result: Value = serde_json::from_slice(&out.stdout).expect("the result JSON");
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "worker": result["worker"],
                "boundary": result["boundary"],
                "changed": result["changed"],
                "stale": result["stale"],
                "relinked": result["relinked"],
                "coverage": result["coverage"],
                "functions": result["functions"],
                "warnings": result["warnings"],
            }))
            .unwrap_or_default()
        );
        result
    }
}

/// The worker folder and the compose file of the run, from the environment.
fn worker_and_compose() -> (PathBuf, Option<PathBuf>) {
    // From the folder of this test: the daemon runs in another.
    let absolute = |path: String, what: &str| {
        std::fs::canonicalize(&path).unwrap_or_else(|error| panic!("{what} {path}: {error}"))
    };
    let worker = absolute(
        std::env::var("III_FX_E2E_WORKER").expect("set III_FX_E2E_WORKER"),
        "III_FX_E2E_WORKER",
    );
    let compose = std::env::var("III_FX_E2E_COMPOSE")
        .ok()
        .filter(|file| !file.is_empty())
        .map(|file| absolute(file, "III_FX_E2E_COMPOSE"));
    (worker, compose)
}

/// `III_FX_E2E_SANDBOX`: the `sandbox` of each check, if set.
fn sandbox() -> Option<String> {
    std::env::var("III_FX_E2E_SANDBOX")
        .ok()
        .filter(|sandbox| !sandbox.is_empty())
}

/// The `boundary` of a check that ran the cases: the `sandbox` asked for,
/// else `vm` or `jail`.
fn ran_in_the_boundary(result: &Value) {
    let boundary = result["boundary"].as_str().unwrap_or_default();
    match sandbox() {
        Some(sandbox) => assert_eq!(boundary, sandbox, "the boundary of sandbox={sandbox}"),
        None => assert!(
            matches!(boundary, "vm" | "jail"),
            "the boundary: {boundary}"
        ),
    }
}

/// Fails with the new bytes kept when the file is not `before` now.
fn same_bytes(interface: &Path, before: &[u8], restore: Restore) {
    let after = std::fs::read(interface).expect("the interface after");
    drop(restore);
    if after != before {
        let kept = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fx-check-e2e-interface.json");
        std::fs::write(&kept, &after).expect("keep the new bytes");
        panic!(
            "the check wrote other bytes to {}; they are in {}",
            interface.display(),
            kept.display()
        );
    }
}

#[test]
#[ignore = "needs KVM or HVF, a sandbox adapter, the network and the build tools"]
fn fx_check_writes_the_interface_the_worker_has() {
    // Dropped last: the bytes are back before the other test reads them.
    let _worker = worker_lock();
    let (worker, compose) = worker_and_compose();
    let interface = worker.join("interface.json");
    let restore = Restore {
        bytes: std::fs::read(&interface).ok(),
        file: interface.clone(),
    };
    let before = restore
        .bytes
        .clone()
        .expect("the worker has an interface.json");

    let daemon = Daemon::start();
    let result = daemon.check(&worker, compose.as_deref(), &[]);
    same_bytes(&interface, &before, restore);
    assert_eq!(result["changed"], Value::Bool(false));
    ran_in_the_boundary(&result);
}

/// `verify=true` on the worker's own file: the run in VMs (`full=true`), then
/// the relink with no VM. Both find the bytes of the file; nothing is written.
#[test]
#[ignore = "needs KVM or HVF, a sandbox adapter, the network and the build tools"]
fn fx_check_verify_finds_the_interface_the_worker_has() {
    // Dropped last: the bytes are back before the other test reads them.
    let _worker = worker_lock();
    let (worker, compose) = worker_and_compose();
    let interface = worker.join("interface.json");
    let restore = Restore {
        bytes: std::fs::read(&interface).ok(),
        file: interface.clone(),
    };
    let before = restore
        .bytes
        .clone()
        .expect("the worker has an interface.json");

    let daemon = Daemon::start();
    let full = daemon.check(&worker, compose.as_deref(), &["verify=true", "full=true"]);
    assert_eq!(full["stale"], Value::Bool(false), "{}", full["diff"]);
    assert_eq!(full["relinked"], Value::Bool(false));
    assert_eq!(full["changed"], Value::Bool(false));
    ran_in_the_boundary(&full);
    let began = Instant::now();
    let relinked = daemon.check(&worker, compose.as_deref(), &["verify=true"]);
    assert_eq!(
        relinked["stale"],
        Value::Bool(false),
        "{}",
        relinked["diff"]
    );
    assert_eq!(relinked["relinked"], Value::Bool(true));
    assert_eq!(relinked["boundary"], Value::Null, "no worker ran");
    assert!(
        began.elapsed() < Duration::from_secs(60),
        "the relink starts no VM"
    );
    same_bytes(&interface, &before, restore);
}
