//! Compose's acceptance run on the real `sandbox-libkrun` adapter.
//!
//! A registry bundle and a `path://` worker with `runtime.base_image` each boot
//! in a microVM that belongs to the adapter, restart after their VM is killed,
//! stop with `compose::down` and are destroyed by `compose::remove`. The bundle
//! run also sends one `sandbox::exec` through the engine's router. Each build
//! lands in the project's `.iii/build/<container>/`, the bundle's package in
//! `.iii/workers/<container>/`, and the `path://` guest never sees a `.iii/`
//! its worker directory holds.
//!
//! Both tests pull the pinned registry packages and boot microVMs, so they need
//! `/dev/kvm` (Linux) or Hypervisor.framework (Apple Silicon) and are ignored by
//! default. CI runs them in `compose-sandbox-e2e-linux`; by hand:
//! `cargo test --locked -p iii --test compose_sandbox_e2e -- --ignored --nocapture`.
//!
//! `a_path_worker_runs_its_own_vm_through_iii_sandbox_run` boots no VM: a fake
//! adapter runs its guest as a process, so it needs neither and always runs.
//!
//! An adapter release not yet in the registry runs from a local build instead:
//! `III_E2E_SANDBOX_LIBKRUN=<path of its binary>` declares it as a `path://`
//! adapter, which is the operator's, so it outlives the last VM.
#![cfg(unix)]

use std::{
    fs::File,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use serde_json::{Value, json};

/// Pinned so a new registry release cannot turn iii's CI red (D5): the first release with
/// sandbox contract 1.4, whose `worker.build`, `worker.binary` and `worker.prune` the explicit VM
/// mode needs (spec 6.6, 6.7).
const SANDBOX_LIBKRUN: &str = "0.5.0";
const ONBOARDING: &str = "0.1.20";

const NAMESPACE: &str = "sbx-e2e";
/// The path of a locally built `sandbox-libkrun` that replaces the pinned release.
const LOCAL_ADAPTER: &str = "III_E2E_SANDBOX_LIBKRUN";
/// What makes a container run in a VM: its adapter, and both `scripts` (spec 3.1).
const EXPLICIT: &str = "    start_after: [sandbox-libkrun]\n    scripts: {build: iii call sandbox::build, run: iii call sandbox::start}\n";
/// The `stop_timeout` of every project below.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long past `stop_timeout` `compose::down` may take.
const DOWN_SLACK: Duration = Duration::from_secs(10);
/// A first `up` downloads the packages and pulls the images.
const FIRST_UP: Duration = Duration::from_secs(15 * 60);
const RECOVERY: Duration = Duration::from_secs(60);
/// A call that only reads, or answers from what is already running.
const SHORT: Duration = Duration::from_secs(30);
/// A call that pulls images or boots a VM.
const LONG: Duration = Duration::from_secs(10 * 60);

fn iii_bin() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_iii"));
    // These fixtures own their engine endpoint and their state. Never inherit
    // the operator's: it would override the managed engine, or move the state
    // out of the private `HOME` these tests inspect.
    command
        .env_remove("III_URL")
        .env_remove("III_COMPOSE_NAMESPACE")
        .env_remove("III_COMPOSE_STATE_DIR")
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1");
    command
}

/// A process from `ps`. It has no `Debug`: `ps` lists every process on the
/// host, and a failed assertion must not print their command lines.
struct Proc {
    pid: u32,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ppid: u32,
    args: String,
}

fn processes() -> Vec<Proc> {
    let output = Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,command="])
        .output()
        .expect("run ps");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
            let (ppid, args) = rest.trim_start().split_once(char::is_whitespace)?;
            Some(Proc {
                pid: pid.parse().ok()?,
                ppid: ppid.parse().ok()?,
                args: args.trim().to_string(),
            })
        })
        .collect()
}

/// This test's `__vm-boot` processes. Their command line names paths under the
/// private `HOME` (the adapter binary in the package cache and the VM state
/// dir), so its unique directory name picks them out from any other VM on the
/// host.
fn vm_boots(home: &Path) -> Vec<Proc> {
    let tag = home
        .file_name()
        .and_then(|name| name.to_str())
        .expect("home directory name");
    processes()
        .into_iter()
        .filter(|process| {
            process.args.contains(tag)
                && process
                    .args
                    .split_whitespace()
                    .any(|arg| arg == "__vm-boot")
        })
        .collect()
}

/// The microVM is the adapter's child, not Compose's. `sandbox-libkrun`
/// re-executes itself as `__vm-boot`, so the parent runs the same executable.
#[cfg(target_os = "linux")]
fn assert_vm_belongs_to_the_adapter(vm: &Proc, compose_pid: u32) {
    let all = processes();
    let parent = all
        .iter()
        .find(|process| process.pid == vm.ppid)
        .expect("the __vm-boot process has no live parent");
    assert_ne!(parent.pid, compose_pid, "__vm-boot is a child of Compose");
    let exe = |process: &Proc| process.args.split_whitespace().next().map(str::to_owned);
    assert_eq!(
        exe(parent),
        exe(vm),
        "the parent of __vm-boot is not the sandbox-libkrun process that re-executed itself"
    );
}

fn sigkill(pid: u32) {
    kill(Pid::from_raw(pid as i32), Signal::SIGKILL).expect("SIGKILL the __vm-boot process");
}

fn wait_for<T>(timeout: Duration, what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn copy_fixture(to: &Path) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sandbox-vm-worker");
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

/// A project with its own `HOME`, engine port and foreground `iii compose --up`.
struct Project {
    dir: tempfile::TempDir,
    home: tempfile::TempDir,
    file: PathBuf,
    port: u16,
    namespace: &'static str,
    compose: Option<Child>,
}

impl Project {
    /// `containers` is the operator's share of the `containers:` mapping, each
    /// entry indented two spaces. The adapter follows exactly as Compose writes
    /// it, pre-declared because `up` would resolve `^0.5` against the live
    /// registry, which a required check cannot depend on (D5). With
    /// [`LOCAL_ADAPTER`] (`III_E2E_SANDBOX_LIBKRUN`) set, it is a `path://`
    /// adapter running that binary instead.
    fn new(containers: &str) -> Self {
        let Some(binary) = std::env::var_os(LOCAL_ADAPTER) else {
            return Self::declaring(&format!(
                "{containers}  # added by compose::add\n  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    version: {SANDBOX_LIBKRUN}\n"
            ));
        };
        // The allowlist the release ships as its default config.
        let project = Self::declaring(&format!(
            "{containers}  sandbox-libkrun:\n    worker: path://./adapter\n    config_override: {{image_allowlist: [python, node]}}\n"
        ));
        // Absolute: the adapter starts in the project's directory, not in this one.
        let binary = std::fs::canonicalize(&binary)
            .unwrap_or_else(|error| panic!("{LOCAL_ADAPTER}={}: {error}", binary.display()));
        let adapter = project.dir.path().join("adapter");
        std::fs::create_dir(&adapter).unwrap();
        std::fs::write(
            adapter.join("iii.worker.yaml"),
            format!(
                "name: sandbox-libkrun\nscripts:\n  start: exec '{}'\n",
                binary.display()
            ),
        )
        .unwrap();
        project
    }

    /// [`Project::new`], with the adapter declared as the operator's, without the generated
    /// marker: it outlives the last VM, so a container can be added again without resolving the
    /// adapter anew (D5, D11).
    fn with_own_adapter(containers: &str) -> Self {
        if std::env::var_os(LOCAL_ADAPTER).is_some() {
            return Self::new(containers);
        }
        Self::declaring(&format!(
            "{containers}  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    version: {SANDBOX_LIBKRUN}\n"
        ))
    }

    /// `containers` is the whole `containers:` mapping.
    fn declaring(containers: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("sbx-e2e-project-")
            .tempdir()
            .unwrap();
        let home = tempfile::Builder::new()
            .prefix("sbx-e2e-home-")
            .tempdir()
            .unwrap();
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let file = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &file,
            format!(
                "stop_timeout: {}s\nstartup_timeout: 120s\nengine:\n  url: ws://127.0.0.1:{port}\ncontainers:\n{containers}",
                STOP_TIMEOUT.as_secs()
            ),
        )
        .unwrap();
        Self {
            dir,
            home,
            file,
            port,
            namespace: NAMESPACE,
            compose: None,
        }
    }

    fn start(&mut self) {
        self.start_with(&[]);
    }

    fn start_with(&mut self, flags: &[&str]) {
        let log = File::create(self.home.path().join("compose.log")).unwrap();
        self.compose = Some(
            iii_bin()
                .current_dir(self.dir.path())
                .env("HOME", self.home.path())
                .args(["compose", "--namespace", self.namespace, "--up"])
                .args(flags)
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .expect("run iii compose --up"),
        );
    }

    /// `iii call` against the project's engine. Compose answers in its own
    /// namespace and the router in `default`, hence the optional namespace.
    fn call(
        &self,
        namespace: Option<&str>,
        function: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let mut command = iii_bin();
        command
            .env("HOME", self.home.path())
            .args(["call", function, "--engine"])
            .arg(format!("ws://127.0.0.1:{}", self.port))
            .args(["--timeout-ms", &timeout.as_millis().to_string()])
            .args(["--json", &payload.to_string()]);
        // The answer as JSON, as a script reads it: with its streams, `compose::*` draws its
        // progress into stderr and prints its answer only with `--print-result`.
        if function.starts_with("compose::") {
            command.arg("--no-follow");
        }
        if let Some(namespace) = namespace {
            command.args(["--namespace", namespace]);
        }
        let output = command.output().expect("run iii call");
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(if stdout.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&stdout).expect("iii call prints JSON")
        })
    }

    /// Compose registers its mutations only once its foreground startup ends, a moment after
    /// the last container reads `ready`. A call the engine does not know yet never ran, so it
    /// is sent again.
    fn compose_call(&self, function: &str, payload: Value, timeout: Duration) -> Value {
        let unknown = format!("Function {function} not found in namespace {NAMESPACE}");
        let deadline = Instant::now() + SHORT;
        loop {
            match self.call(Some(NAMESPACE), function, payload.clone(), timeout) {
                Err(error) if error.contains(&unknown) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                answer => {
                    return answer.unwrap_or_else(|error| panic!("{function} failed: {error}"));
                }
            }
        }
    }

    fn state(&self, key: &str) -> Option<String> {
        let status = self
            .call(Some(NAMESPACE), "compose::status", json!({}), SHORT)
            .ok()?;
        status["containers"]
            .as_array()?
            .iter()
            .find(|container| container["container"] == key)?["state"]
            .as_str()
            .map(str::to_owned)
    }

    /// The running process of `key`, once one is: the host command of a container
    /// that runs its own VM.
    fn pid(&self, key: &str) -> Option<u32> {
        let status = self
            .call(Some(NAMESPACE), "compose::status", json!({}), SHORT)
            .ok()?;
        let pid = status["containers"]
            .as_array()?
            .iter()
            .find(|container| container["container"] == key)?["pid"]
            .as_u64()?;
        Some(pid as u32)
    }

    /// SIGKILLs the host command of `key`, then waits for `state`.
    fn kill_command(&self, key: &str, state: &str) {
        let command = self.pid(key).expect("a running command");
        // Compose runs a script as `sh -c <script>` in a process group of its own. A shell
        // that does not exec its last command (dash, Ubuntu's sh) is the pid compose reports,
        // so SIGKILL the group: the whole command dies at once, as in a crash, rather than
        // leaving `iii call sandbox::start` to be stopped gracefully by compose's group SIGTERM.
        nix::sys::signal::killpg(Pid::from_raw(command as i32), Signal::SIGKILL)
            .expect("SIGKILL the command's process group");
        wait_for(SHORT, &format!("{key} to read {state}"), || {
            (self.pid(key) != Some(command) && self.state(key).as_deref() == Some(state))
                .then_some(())
        });
    }

    fn wait_ready(&mut self, key: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if self.state(key).as_deref() == Some("ready") {
                return;
            }
            if let Some(status) = self.compose.as_mut().and_then(|c| c.try_wait().unwrap()) {
                panic!("compose exited with {status} before {key} was ready");
            }
            assert!(
                Instant::now() < deadline,
                "{key} not ready within {timeout:?}"
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// The one VM the project runs. Call it before anything else boots one,
    /// such as an ephemeral sandbox.
    fn only_vm(&self) -> Proc {
        wait_for(SHORT, "exactly one __vm-boot process", || {
            let mut boots = vm_boots(self.home.path());
            (boots.len() == 1).then(|| boots.remove(0))
        })
    }

    /// `restart: always` brings the worker back after its VM was killed.
    fn recovers_after_kill(&self, key: &str, killed: u32) {
        wait_for(
            RECOVERY,
            &format!("{key} ready again after its VM was killed"),
            || {
                // The killed process can linger until the adapter reaps it, and a
                // `ready` read before the exit is noticed is the old VM's. Only a
                // new VM proves the restart, and `ready` after it is the new one's.
                let reborn = vm_boots(self.home.path()).iter().any(|vm| vm.pid != killed);
                (reborn && self.state(key).as_deref() == Some("ready")).then_some(())
            },
        );
    }

    fn down(&self) {
        let began = Instant::now();
        let down = self.compose_call("compose::down", json!({}), SHORT);
        let took = began.elapsed();
        assert_eq!(down["status"], "ok", "{down}");
        assert!(
            took <= STOP_TIMEOUT + DOWN_SLACK,
            "compose::down took {took:?}, past stop_timeout {STOP_TIMEOUT:?} + {DOWN_SLACK:?}"
        );
        wait_for(DOWN_SLACK, "no __vm-boot process to remain", || {
            vm_boots(self.home.path()).is_empty().then_some(())
        });
    }

    fn up_again(&mut self, key: &str) {
        let up = self.compose_call("compose::up", json!({}), LONG);
        assert_eq!(up["status"], "ok", "{up}");
        self.wait_ready("sandbox-libkrun", SHORT);
        self.wait_ready(key, SHORT);
    }

    /// Spec 3.2: container `key`'s VM build sits in `.iii/build/<key>/`, made from its package
    /// in `.iii/workers/<key>/` when it has one, each directory with its `.gitignore` of `*`.
    /// Nothing of Compose's lands at the project's root.
    fn assert_project_dirs(&self, key: &str, package: bool) {
        let root = self.dir.path();
        let build = root.join(".iii/build").join(key);
        let record: Value = serde_json::from_slice(
            &std::fs::read(build.join("build.json"))
                .unwrap_or_else(|error| panic!("no {}/build.json: {error}", build.display())),
        )
        .unwrap();
        let image = record["image"]["file"]
            .as_str()
            .unwrap_or_else(|| panic!("not a VM build: {record}"));
        assert!(build.join(image).is_file(), "no image beside {record}");
        let kind = if package { "package" } else { "path" };
        assert_eq!(record["source"]["kind"], kind, "{record}");
        if package {
            let copy = root.join(".iii/workers").join(key);
            let files = std::fs::read_dir(&copy).map(|entries| entries.count());
            assert!(
                files.is_ok_and(|files| files > 0),
                "no package in {}",
                copy.display()
            );
        }
        // `.iii/workers/` is there whenever a package is, the generated adapter's included.
        for dir in [".iii/build", ".iii/workers"].map(|dir| root.join(dir)) {
            if dir.exists() {
                let ignore = dir.join(".gitignore");
                let text = std::fs::read_to_string(&ignore).unwrap_or_default();
                assert_eq!(text, "*\n", "{}", ignore.display());
            }
        }
        for old in [".workers", ".build"] {
            assert!(!root.join(old).exists(), "Compose wrote {old} at the root");
        }
    }

    /// What `rm` destroys: one directory per VM the adapter has booted.
    fn vm_states(&self) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(self.home.path().join(".iii/sandbox/workers"))
            .map(|entries| entries.map(|entry| entry.unwrap().file_name()).collect())
            .unwrap_or_default()
    }

    /// Removes the project's only VM container with `prune`. Its VM state and data go, and so
    /// does the generated adapter, because its last VM went (D11).
    fn remove_last_vm(&self, key: &str) {
        // Proves HOME reached the adapter and this is the directory it uses.
        assert!(
            !self.vm_states().is_empty(),
            "the adapter kept no VM state under $HOME/.iii/sandbox/workers before rm"
        );
        self.remove(key, true);

        let left = self.vm_states();
        assert!(left.is_empty(), "rm left VM state behind: {left:?}");
        let build = self.dir.path().join(".iii/build").join(key);
        assert!(!build.exists(), "rm left {} behind", build.display());
        let file = std::fs::read_to_string(&self.file).unwrap();
        assert!(
            std::env::var_os(LOCAL_ADAPTER).is_some() || !file.contains("sandbox-libkrun"),
            "the generated adapter outlived its last VM:\n{file}"
        );
    }

    /// `compose::remove`, with `prune` or without (spec 8.2).
    fn remove(&self, key: &str, prune: bool) {
        let accepted = self.compose_call(
            "compose::remove",
            json!({ "worker": key, "prune": prune }),
            LONG,
        );
        self.finish("compose::remove", &accepted);
    }

    /// Waits for the operation `accepted` names, and requires it to succeed.
    fn finish(&self, function: &str, accepted: &Value) {
        let operation_id = accepted["operation_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{function} returned no operation: {accepted}"))
            .to_owned();
        let finished = wait_for(LONG, &format!("{function} to finish"), || {
            let operation = self.compose_call(
                "compose::operation",
                json!({ "operation_id": operation_id }),
                SHORT,
            );
            (operation["status"] != "running").then_some(operation)
        });
        assert_eq!(finished["status"], "succeeded", "{finished}");
    }

    fn shutdown(&mut self) {
        let pid = self.compose.as_ref().expect("compose is running").id();
        kill(Pid::from_raw(pid as i32), Signal::SIGTERM).expect("SIGTERM compose");
        let status = wait_for(
            Duration::from_secs(60),
            "compose to exit after SIGTERM",
            || self.compose.as_mut().and_then(|c| c.try_wait().unwrap()),
        );
        self.compose = None;
        assert!(status.success(), "compose exited with {status}");
    }

    fn compose_log_tail(&self) -> String {
        let log = std::fs::read_to_string(self.home.path().join("compose.log")).unwrap_or_default();
        let lines: Vec<&str> = log.lines().collect();
        lines[lines.len().saturating_sub(80)..].join("\n")
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("--- compose output (tail) ---\n{}", self.compose_log_tail());
        }
        if let Some(mut compose) = self.compose.take() {
            let _ = kill(Pid::from_raw(compose.id() as i32), Signal::SIGTERM);
            let deadline = Instant::now() + Duration::from_secs(30);
            while compose.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = compose.kill();
            let _ = compose.wait();
        }
        // Never leave a microVM behind on a runner or a developer machine.
        for vm in vm_boots(self.home.path()) {
            let _ = kill(Pid::from_raw(vm.pid as i32), Signal::SIGKILL);
        }
    }
}

/// `sandbox::create`, `sandbox::exec` and `sandbox::stop` through the engine's
/// router, which forwards them to `sandbox-libkrun::*` in the owner's namespace.
fn sandbox_exec_through_the_router(project: &Project) {
    let created = project
        .call(None, "sandbox::create", json!({ "image": "python" }), LONG)
        .expect("sandbox::create through the router");
    let sandbox_id = created["sandbox_id"]
        .as_str()
        .unwrap_or_else(|| panic!("sandbox::create returned no sandbox_id: {created}"))
        .to_owned();

    let exec = project
        .call(
            None,
            "sandbox::exec",
            json!({ "sandbox_id": sandbox_id, "cmd": "python3", "args": ["-c", "print(1)"] }),
            LONG,
        )
        .expect("sandbox::exec through the router");
    assert_eq!(exec["exit_code"], 0, "{exec}");
    assert_eq!(exec["stdout"], "1\n", "{exec}");

    project
        .call(
            None,
            "sandbox::stop",
            json!({ "sandbox_id": sandbox_id, "wait": true }),
            LONG,
        )
        .expect("sandbox::stop through the router");
}

#[test]
#[ignore = "boots microVMs; run by compose-sandbox-e2e-linux"]
#[serial_test::serial(sandbox_vm)]
fn a_registry_bundle_runs_through_sandbox_libkrun() {
    let mut project = Project::new(&format!(
        "  onboarding:\n    worker: package://onboarding\n    version: {ONBOARDING}\n    restart: always\n{EXPLICIT}"
    ));
    let declared = std::fs::read(&project.file).unwrap();

    project.start();
    project.wait_ready("sandbox-libkrun", FIRST_UP);
    project.wait_ready("onboarding", FIRST_UP);
    project.assert_project_dirs("onboarding", true);
    // Compose takes the generated adapter as its own and does not re-resolve it.
    assert_eq!(
        std::fs::read(&project.file).unwrap(),
        declared,
        "up rewrote a file that already declares the adapter"
    );

    let vm = project.only_vm();
    #[cfg(target_os = "linux")]
    assert_vm_belongs_to_the_adapter(&vm, project.compose.as_ref().unwrap().id());
    let bundle_vm = vm.pid;

    wait_for(SHORT, "an onboarding log entry", || {
        let logs = project.compose_call(
            "compose::logs",
            json!({ "container": "onboarding", "tail": 50, "wait_ms": 2000 }),
            SHORT,
        );
        let entries = logs["containers"][0]["entries"].as_array()?;
        (!entries.is_empty()).then_some(())
    });

    sandbox_exec_through_the_router(&project);

    sigkill(bundle_vm);
    project.recovers_after_kill("onboarding", bundle_vm);

    project.down();
    project.up_again("onboarding");
    project.remove_last_vm("onboarding");
    project.shutdown();
}

#[test]
#[ignore = "boots microVMs; run by compose-sandbox-e2e-linux"]
#[serial_test::serial(sandbox_vm)]
fn a_local_base_image_worker_runs_and_syncs_its_source() {
    let mut project = Project::new(&format!(
        "  sandbox-vm-worker:\n    worker: path://./sandbox-vm-worker\n    restart: always\n{EXPLICIT}"
    ));
    let worker_dir = project.dir.path().join("sandbox-vm-worker");
    copy_fixture(&worker_dir);
    let reply = worker_dir.join("reply.txt");

    // The guest registers `sandbox-vm-worker::hello` a moment after the worker
    // does, and a restart replaces the text only once the new VM is up.
    let expect_reply = |project: &Project, expected: &str| {
        let mut seen = Value::Null;
        let deadline = Instant::now() + SHORT;
        while Instant::now() < deadline {
            match project.call(
                Some(NAMESPACE),
                "sandbox-vm-worker::hello",
                json!({}),
                SHORT,
            ) {
                Ok(answer) if answer == expected => return,
                Ok(answer) => seen = answer,
                Err(error) => seen = Value::String(error),
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        panic!("sandbox-vm-worker::hello never returned {expected:?}; last answer {seen}");
    };
    // Spec 3.2 and 9.3: `.iii/` never reaches a guest, and with it `.iii/build/` and
    // `.iii/workers/`, here in the worker's own directory as under `path://.`: neither in
    // `/workspace` nor in the image, whose build manifest would list it although a boot deletes
    // `/workspace/.iii`. `round` adds a file to `.iii/build/leak/` and `.iii/workers/leak/`.
    let leak = |round: &str| {
        for dir in [".iii/build/leak", ".iii/workers/leak"] {
            let dir = worker_dir.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(round), round).unwrap();
        }
    };
    let expect_no_iii = |project: &Project, when: &str| {
        let mut seen = Value::Null;
        let deadline = Instant::now() + SHORT;
        while Instant::now() < deadline {
            match project.call(
                Some(NAMESPACE),
                "sandbox-vm-worker::sees-iii",
                json!({}),
                SHORT,
            ) {
                Ok(answer) => {
                    assert_eq!(
                        answer,
                        json!({ "iii": false, "built": false }),
                        "{when}: .iii reached /workspace (iii) or the image (built), or the \
                         guest has no build manifest that lists index.js (built: null)"
                    );
                    return;
                }
                Err(error) => seen = Value::String(error),
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        panic!("{when}: sandbox-vm-worker::sees-iii never answered; last error {seen}");
    };

    // The build's copy and the run's copy.
    leak("start");
    project.start();
    project.wait_ready("sandbox-libkrun", FIRST_UP);
    project.wait_ready("sandbox-vm-worker", FIRST_UP);
    project.assert_project_dirs("sandbox-vm-worker", false);
    expect_reply(&project, &std::fs::read_to_string(&reply).unwrap());
    expect_no_iii(&project, "after the first start");

    // The live sync carries a change of reply.txt, and not what lands in `.iii/` just before.
    leak("live");
    let live = "hello from the live sync";
    std::fs::write(&reply, live).unwrap();
    expect_reply(&project, live);
    expect_no_iii(&project, "after the live sync");

    // The restart syncs the host copy of the source into the VM again.
    leak("restart");
    let rewritten = "hello from the second sync";
    std::fs::write(&reply, rewritten).unwrap();
    let restarted = project.compose_call(
        "compose::restart",
        json!({ "worker": "sandbox-vm-worker" }),
        LONG,
    );
    assert_eq!(restarted["status"], "ok", "{restarted}");
    expect_reply(&project, rewritten);
    expect_no_iii(&project, "after the restart");

    let worker_vm = project.only_vm().pid;
    sigkill(worker_vm);
    project.recovers_after_kill("sandbox-vm-worker", worker_vm);

    project.down();
    project.up_again("sandbox-vm-worker");
    expect_no_iii(&project, "after down and up");
    project.remove_last_vm("sandbox-vm-worker");
    project.shutdown();
}

/// The base image of the binary package below: Node, which its `run` starts.
const NODE_IMAGE: &str = "docker.io/iiidev/node:latest";
/// The binary package below, as its lock entry names it.
const BINARY_PACKAGE: &str = "iii-e2e-binary";

/// A `binary` package whose "Linux build" is a shell `run` that starts a Node worker, which
/// registers `iii-e2e-binary::hello`. Its manifest's `scripts.install` installs the SDK in the
/// build, as a binary package's manifest may (contract 1.4).
fn binary_package() -> Vec<u8> {
    package(&[
        (
            "iii.worker.yaml",
            0o644,
            "name: iii-e2e-binary\nscripts:\n  install: npm install\n",
        ),
        (
            "package.json",
            0o644,
            r#"{"name": "iii-e2e-binary", "private": true, "type": "module", "dependencies": {"iii-sdk": "0.24.6"}}"#,
        ),
        (
            "index.js",
            0o644,
            "import { registerWorker } from 'iii-sdk'\nconst iii = registerWorker()\niii.registerFunction('iii-e2e-binary::hello', async () => 'hello from a binary in a VM')\n",
        ),
        (
            "run",
            0o755,
            "#!/bin/sh\ncd /workspace && exec node index.js\n",
        ),
    ])
}

/// The archive of a package: `(name, mode, content)` of each file.
fn package(files: &[(&str, u32, &str)]) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut archive = tar::Builder::new(encoder);
    for &(name, mode, body) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        archive
            .append_data(&mut header, name, body.as_bytes())
            .unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap()
}

/// Serves `body` to every request on a local port for the rest of the test process, and answers
/// its URL: the artifact URL a lock entry downloads from.
fn serve(body: Vec<u8>) -> String {
    use std::io::{Read, Write};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/{BINARY_PACKAGE}.tar.gz",
        listener.local_addr().unwrap()
    );
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0_u8; 8192];
            let _ = stream.read(&mut request);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    url
}

/// Spec 4.2, 7.5: a registry binary whose container sets `runtime.base_image` runs its Linux
/// build in a VM, and its lock entry says so (`vm: true`).
///
/// To pin the worker and its guest reply without depending on a published package, this one is
/// made here (see [`binary_package`]): served from a local HTTP server and locked in
/// `worker-compose.lock` as the registry would lock it, with a build for every Linux target, so
/// the registry is never asked for it.
#[test]
#[ignore = "boots microVMs; run by compose-sandbox-e2e-linux"]
#[serial_test::serial(sandbox_vm)]
fn a_registry_binary_runs_its_linux_build_in_a_vm() {
    use sha2::Digest;
    let archive = binary_package();
    let digest = hex::encode(sha2::Sha256::digest(&archive));
    let url = serve(archive);
    let worker = format!("package://api.workers.iii.dev/{BINARY_PACKAGE}");
    let mut project = Project::new(&format!(
        "  indexer:\n    worker: {worker}\n    version: 1.0.0\n    runtime:\n      base_image: {NODE_IMAGE}\n{EXPLICIT}"
    ));
    let artifacts: serde_json::Map<String, Value> = ["x86_64", "aarch64"]
        .into_iter()
        .flat_map(|arch| ["musl", "gnu"].map(|libc| format!("{arch}-unknown-linux-{libc}")))
        .map(|target| (target, json!({ "sha256": digest, "url": url })))
        .collect();
    let lock = json!({
        "version": 1,
        "containers": {
            "indexer": {
                "worker": worker,
                "requested": "1.0.0",
                "vm": true,
                "resolved": {
                    "name": BINARY_PACKAGE,
                    "version": "1.0.0",
                    "type": "binary",
                    "artifacts": artifacts,
                },
            },
        },
    });
    let lock_path = project.dir.path().join("worker-compose.lock");
    std::fs::write(&lock_path, serde_yaml::to_string(&lock).unwrap()).unwrap();

    project.start();
    project.wait_ready("sandbox-libkrun", FIRST_UP);
    project.wait_ready("indexer", FIRST_UP);
    project.assert_project_dirs("indexer", true);
    let answer = wait_for(SHORT, "iii-e2e-binary::hello", || {
        project
            .call(Some(NAMESPACE), "iii-e2e-binary::hello", json!({}), SHORT)
            .ok()
    });
    assert_eq!(answer, "hello from a binary in a VM");

    let locked: Value =
        serde_yaml::from_str(&std::fs::read_to_string(&lock_path).unwrap()).unwrap();
    assert_eq!(locked["containers"]["indexer"]["vm"], true, "{locked}");
    let root = project.dir.path();
    assert!(root.join(".iii/workers/indexer/run").is_file());
    let record: Value =
        serde_json::from_slice(&std::fs::read(root.join(".iii/build/indexer/build.json")).unwrap())
            .unwrap();
    assert_eq!(
        record["image"]["base_image"]["declared"], NODE_IMAGE,
        "{record}"
    );
    let logs = project.compose_call(
        "compose::logs",
        json!({ "container": "indexer", "tail": 500 }),
        SHORT,
    );
    assert!(
        logs.to_string().contains("the guest runs run from"),
        "the build did not say which executable runs: {logs}"
    );

    project.remove_last_vm("indexer");
    project.shutdown();
}

/// `--no-vm`: every worker that the file puts in a VM, or that `up` would write into one, runs as
/// a process of this host, with no adapter: a bundle, a `binary` package locked for a VM, and
/// `path://` workers with and without a command of their own. The file and the lock stay as they are.
#[test]
#[serial_test::serial(sandbox_vm)]
fn without_vms_the_workers_of_the_file_run_on_the_host() {
    use sha2::Digest;
    let guest = this_test_binary_runs("fake_guest").join(" ");
    // What makes the guest one is in the manifests' `env`, which a VM gives its worker too.
    let manifest = |start: &str| {
        format!(
            "runtime: {{base_image: python}}\nenv: {{{FAKE_GUEST}: '1'}}\nscripts:\n  start: {start}\n"
        )
    };
    let vm = |key: &str, command: &str| {
        format!(
            "    scripts:\n      build: iii call sandbox::build worker={key}\n      \
             run: \"iii call sandbox::start worker={key}{command}\"\n"
        )
    };
    let env = format!("    environment: {{{FAKE_GUEST}: '1'}}\n");
    let mut project = Project::declaring(&format!(
        "  local:\n    worker: path://./local\n{}  own:\n    worker: path://./own\n{}  \
         plain:\n    worker: path://./plain\n  \
         bundled:\n    worker: package://api.workers.iii.dev/bundled\n    version: 1.0.0\n  \
         binary:\n    worker: package://api.workers.iii.dev/binary\n    version: 1.0.0\n{env}    \
         runtime: {{base_image: python}}\n{}",
        vm("local", ""),
        vm("own", &format!(" 'command={guest}'")),
        vm("binary", ""),
    ));
    let root = project.dir.path().to_path_buf();
    for (key, manifest) in [
        ("local", manifest(&guest)),
        // The line's own command wins over this one, which would fail.
        ("own", manifest("exit 1")),
        ("plain", manifest(&guest)),
    ] {
        std::fs::create_dir(root.join(key)).unwrap();
        std::fs::write(root.join(key).join("iii.worker.yaml"), manifest).unwrap();
    }
    let program = format!("#!/bin/sh\nexec {guest}\n");
    let packages = [
        (
            "bundled",
            "bundle",
            package(&[("iii.worker.yaml", 0o644, &manifest(&guest))]),
        ),
        ("binary", "binary", package(&[("binary", 0o755, &program)])),
    ];
    let mut locked = serde_json::Map::new();
    for (key, kind, archive) in packages {
        let digest = hex::encode(sha2::Sha256::digest(&archive));
        let url = serve(archive);
        let artifacts: serde_json::Map<String, Value> = [
            "x86_64-unknown-linux-musl",
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-musl",
            "aarch64-unknown-linux-gnu",
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
        ]
        .into_iter()
        .map(|target| (target.to_string(), json!({ "sha256": digest, "url": url })))
        .collect();
        let mut entry = json!({
            "worker": format!("package://api.workers.iii.dev/{key}"),
            "requested": "1.0.0",
            "resolved": { "name": key, "version": "1.0.0", "type": kind, "artifacts": artifacts },
        });
        if kind == "binary" {
            entry["vm"] = json!(true);
        }
        locked.insert(key.to_string(), entry);
    }
    let lock = root.join("worker-compose.lock");
    let locked = json!({ "version": 1, "containers": locked });
    std::fs::write(&lock, serde_yaml::to_string(&locked).unwrap()).unwrap();
    let files = [project.file.clone(), lock];
    let texts = || {
        files
            .each_ref()
            .map(|file| std::fs::read_to_string(file).unwrap())
    };
    let before = texts();

    project.start_with(&["--no-vm"]);
    for key in ["local", "own", "plain", "bundled", "binary"] {
        project.wait_ready(key, SHORT);
        let alive = project.call(Some(NAMESPACE), &format!("{key}::alive"), json!({}), SHORT);
        assert!(
            alive.as_ref().is_ok_and(|alive| alive["pid"].is_u64()),
            "{key}: {alive:?}"
        );
    }
    assert_eq!(texts(), before);
    project.shutdown();
}

/// An engine, for copies of one project that share nothing else.
struct SharedEngine {
    host: Project,
}

impl SharedEngine {
    fn start() -> Self {
        let mut host = Project::declaring("  {}\n");
        host.namespace = "engine-host";
        host.start();
        wait_for(SHORT, "the engine", || {
            std::net::TcpStream::connect(("127.0.0.1", host.port)).ok()
        });
        Self { host }
    }

    /// A copy of the project in its own directory, started.
    fn copy(&self, workers: &[&str], required: bool, flags: &[&str]) -> Project {
        let mut copy = self.write_copy(workers, required);
        self.start_copy(&mut copy, flags);
        copy
    }

    fn start_copy(&self, copy: &mut Project, flags: &[&str]) {
        let url = format!("ws://127.0.0.1:{}", copy.port);
        copy.start_with(&[&["--engine", &url], flags].concat());
    }

    /// The files of a copy: the fake adapter, `workers` in its VMs, and `web`, if it is one of
    /// them, on the host.
    fn write_copy(&self, workers: &[&str], required: bool) -> Project {
        let (vms, on_host): (Vec<&str>, Vec<&str>) =
            workers.iter().copied().partition(|key| *key != "web");
        let mut containers = String::new();
        for key in workers {
            containers.push_str(&format!(
                "  {key}:\n    worker: path://./{key}\n    environment: {{{FAKE_GUEST}: '1'}}\n"
            ));
            if vms.contains(key) {
                containers.push_str(EXPLICIT);
            }
        }
        let mut project = Project::declaring("");
        project.port = self.host.port;
        std::fs::write(
            &project.file,
            format!(
                "required_default: {required}\nstop_timeout: 5s\nstartup_timeout: 30s\n\
                 containers:\n  sandbox-libkrun:\n    worker: path://./adapter\n    \
                 environment: {{{FAKE_ADAPTER}: '1'}}\n{containers}"
            ),
        )
        .unwrap();
        let root = project.dir.path().to_path_buf();
        write_fake_adapter_and_guests(&root, workers);
        let guest = this_test_binary_runs("fake_guest").join(" ");
        for (keys, image) in [(&vms, "runtime: {base_image: python}\n"), (&on_host, "")] {
            for key in keys {
                std::fs::write(
                    root.join(key).join("iii.worker.yaml"),
                    format!("{image}scripts:\n  start: exec {guest}\n"),
                )
                .unwrap();
            }
        }
        seed_builds(&root, &vms);
        project
    }

    /// Calls `worker` once: the pid and the directory of the process that answers. The adapter's
    /// is that of its VMs.
    fn who(&self, worker: &str, ms: u64) -> Result<(u32, PathBuf), String> {
        let (function, payload) = (format!("{worker}::alive"), json!({ "ms": ms }));
        let alive = self.host.call(Some(NAMESPACE), &function, payload, SHORT)?;
        Ok((
            alive["pid"].as_u64().unwrap() as u32,
            PathBuf::from(alive["dir"].as_str().unwrap()),
        ))
    }

    /// Waits until the `worker` of `copy` answers, from its directory `dir`, and returns its pid.
    fn answered_by(&self, copy: &Project, worker: &str, dir: &str) -> u32 {
        let dir = copy.dir.path().canonicalize().unwrap().join(dir);
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let answered = self.who(worker, 0);
            match &answered {
                Ok((pid, from)) if *from == dir => return *pid,
                _ => assert!(
                    Instant::now() < deadline,
                    "{worker} from {}: {answered:?}\n{}",
                    dir.display(),
                    copy.compose_log_tail()
                ),
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Calls `worker` all the time while `during` runs, long calls included, and requires an
    /// answer to every call.
    fn with_no_failed_call<T>(&self, worker: &str, during: impl FnOnce() -> T) -> T {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        /// Ends the calls when `during` fails too.
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, SeqCst);
            }
        }
        let done = AtomicBool::new(false);
        let (result, failed) = std::thread::scope(|scope| {
            let calls: Vec<_> = [0, 0, 300, 2_000]
                .into_iter()
                .map(|ms| {
                    let done = &done;
                    scope.spawn(move || {
                        let mut failed = Vec::new();
                        while !done.load(SeqCst) {
                            failed.extend(self.who(worker, ms).err());
                        }
                        failed
                    })
                })
                .collect();
            let ends = Done(&done);
            let result = during();
            drop(ends);
            let calls = calls.into_iter().flat_map(|calls| calls.join().unwrap());
            (result, calls.collect::<Vec<String>>())
        });
        assert!(failed.is_empty(), "{} failed: {failed:#?}", failed.len());
        result
    }

    /// A copy whose file puts `workers` in VMs takes over from a copy started with `first`: it
    /// waits for the stop of that one, then every worker of it runs.
    fn vms_take_over(self, workers: &[&str], first: &[&str], flags: &[&str], required: bool) {
        let case = format!("{first:?}, then {flags:?}, required: {required}");
        eprintln!("--- {case}");
        // The directory of a worker's process: the adapter's in a VM, its own on the host.
        let at = |key| match key == "web" || first.contains(&"--no-vm") {
            true => key,
            false => "adapter",
        };
        let mut a = self.copy(workers, required, first);
        for key in workers {
            self.answered_by(&a, key, at(key));
        }
        let mut b = self.copy(workers, required, &[&["--take-over"], flags].concat());
        wait_for(SHORT, "the second copy to wait for the first", || {
            b.compose_log_tail()
                .contains("waiting for the worker that holds its name to stop")
                .then_some(())
        });
        std::thread::sleep(Duration::from_secs(2));
        for key in workers {
            self.answered_by(&a, key, at(key));
        }
        a.shutdown();
        for key in workers {
            let dir = if *key == "web" { "web" } else { "adapter" };
            self.answered_by(&b, key, dir);
        }
        // Its `up` ends well: from then on it answers `compose::*`.
        for key in ["sandbox-libkrun"].iter().chain(workers) {
            b.wait_ready(key, SHORT);
        }
        let log = b.compose_log_tail();
        assert!(!log.contains("STARTUP_TIMEOUT"), "{case}: {log}");
        b.shutdown();
    }
}

fn is_running(pid: u32) -> bool {
    kill(Pid::from_raw(pid as i32), None).is_ok()
}

/// The VMs of a copy boot through its adapter, which cannot have its name while the first copy
/// runs: it waits for the stop of that copy too.
#[test]
#[serial_test::serial(sandbox_vm)]
fn a_copy_with_vms_takes_over_from_a_copy_with_vms() {
    for (flags, required) in [
        ("--leave-running app", false),
        ("", true),
        ("--leave-running app --leave-running sandbox-libkrun", true),
    ] {
        let flags: Vec<_> = flags.split_whitespace().collect();
        SharedEngine::start().vms_take_over(&["app", "app2", "web"], &[], &flags, required);
    }
}

#[test]
#[serial_test::serial(sandbox_vm)]
fn a_copy_with_vms_takes_over_from_a_copy_without() {
    for required in [true, false] {
        SharedEngine::start().vms_take_over(&["app"], &["--no-vm"], &[], required);
    }
}

/// The VMs of the first copy end with its adapter, so its adapter is the last one it stops.
#[test]
#[serial_test::serial(sandbox_vm)]
fn a_copy_without_vms_takes_over_from_a_copy_with_vms_with_no_failed_call() {
    for required in [true, false] {
        let engine = SharedEngine::start();
        let mut a = engine.copy(&["app"], required, &[]);
        let vm = engine.answered_by(&a, "app", "adapter");
        let mut b = engine.with_no_failed_call("app", || {
            let b = engine.copy(&["app"], required, &["--no-vm", "--take-over"]);
            engine.answered_by(&b, "app", "app");
            wait_for(SHORT, "the first copy to stop its VM", || {
                (!is_running(vm)).then_some(())
            });
            b
        });
        b.wait_ready("app", SHORT);
        a.shutdown();
        engine.answered_by(&b, "app", "app");
        let booted = fake_adapter_calls(b.dir.path(), "worker::start");
        assert_eq!(booted, Vec::<Value>::new());
        b.shutdown();
    }
}

/// A worker that is not `required` and does not start on the host stays with the first copy, as
/// one that only the first copy has: the adapter that its VM needs goes on there.
#[test]
#[serial_test::serial(sandbox_vm)]
fn a_vm_worker_that_is_not_taken_over_goes_on_in_the_first_copy() {
    for second_has in ["app", "web"] {
        let engine = SharedEngine::start();
        let mut a = engine.copy(&["app"], false, &[]);
        let vm = engine.answered_by(&a, "app", "adapter");
        let mut b = engine.write_copy(&[second_has], false);
        if second_has == "app" {
            let manifest = "runtime: {base_image: python}\nscripts: {start: exit 3}\n";
            std::fs::write(b.dir.path().join("app/iii.worker.yaml"), manifest).unwrap();
        }
        engine.start_copy(&mut b, &["--no-vm", "--take-over"]);
        b.wait_ready("sandbox-libkrun", SHORT);
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(engine.answered_by(&a, "app", "adapter"), vm);
        // It still follows the VM through the log that is open.
        let log = std::fs::read_to_string(a.home.path().join("compose.log")).unwrap();
        assert!(!log.contains("exited unexpectedly"), "{log}");
        a.shutdown();
        wait_for(SHORT, "the VM to end with the first copy", || {
            (!is_running(vm)).then_some(())
        });
        b.shutdown();
    }
}

/// An adapter that runs no VM of the file is handed over as any other worker.
#[test]
#[serial_test::serial(sandbox_vm)]
fn a_take_over_of_an_adapter_with_no_vm_worker_fails_no_call() {
    let engine = SharedEngine::start();
    let mut a = engine.copy(&["web"], true, &[]);
    let old = engine.answered_by(&a, "web", "web");
    let mut b = engine.with_no_failed_call("web", || {
        let b = engine.copy(&["web"], true, &["--take-over"]);
        engine.answered_by(&b, "web", "web");
        wait_for(SHORT, "the first copy to stop its worker", || {
            (!is_running(old)).then_some(())
        });
        b
    });
    b.wait_ready("sandbox-libkrun", SHORT);
    let log = b.compose_log_tail();
    assert!(!log.contains("waiting for the worker"), "{log}");
    a.shutdown();
    b.shutdown();
}

/// `--no-vm --leave-running` of a worker that the first copy runs in a VM: the VM goes on for as
/// long as the adapter that booted it, so the adapter is to be named too.
#[test]
#[serial_test::serial(sandbox_vm)]
fn a_vm_worker_is_left_running_with_its_adapter() {
    for adapter_named in [true, false] {
        let engine = SharedEngine::start();
        let mut a = engine.copy(&["app"], true, &[]);
        let vm = engine.answered_by(&a, "app", "adapter");
        let mut flags = vec!["--no-vm", "--take-over", "--leave-running", "app"];
        if adapter_named {
            flags.extend(["--leave-running", "sandbox-libkrun"]);
        }
        let mut b = engine.copy(&["app"], true, &flags);
        engine.answered_by(&b, "app", "app");
        b.wait_ready("app", SHORT);
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(is_running(vm), adapter_named, "{}", a.compose_log_tail());
        a.shutdown();
        wait_for(SHORT, "the VM to end with the first copy", || {
            (!is_running(vm)).then_some(())
        });
        engine.answered_by(&b, "app", "app");
        b.shutdown();
    }
}

/// Spec 8.2: `compose::remove` keeps a VM's data disk, which the container added again under the
/// same key boots on, and `prune=true` deletes it.
#[test]
#[ignore = "boots microVMs; run by compose-sandbox-e2e-linux"]
#[serial_test::serial(sandbox_vm)]
fn compose_remove_keeps_the_data_disk_unless_prune() {
    let mut project = Project::with_own_adapter(&format!(
        "  sandbox-vm-worker:\n    worker: path://./sandbox-vm-worker\n{EXPLICIT}"
    ));
    copy_fixture(&project.dir.path().join("sandbox-vm-worker"));
    project.start();
    project.wait_ready("sandbox-libkrun", FIRST_UP);
    project.wait_ready("sandbox-vm-worker", FIRST_UP);
    let kept = |project: &Project| {
        project.call(Some(NAMESPACE), "sandbox-vm-worker::kept", json!({}), SHORT)
    };
    wait_for(SHORT, "sandbox-vm-worker::keep", || {
        project
            .call(
                Some(NAMESPACE),
                "sandbox-vm-worker::keep",
                json!({ "text": "written before rm" }),
                SHORT,
            )
            .ok()
    });
    assert_eq!(kept(&project).unwrap(), "written before rm");

    // Without prune the runtime state goes and the data disk stays.
    project.remove("sandbox-vm-worker", false);
    let workers = project.home.path().join(".iii/sandbox/workers");
    let disks: Vec<PathBuf> = project
        .vm_states()
        .into_iter()
        .map(|state| workers.join(state))
        .filter(|vm| vm.join("upper.ext4").is_file())
        .collect();
    assert_eq!(
        disks.len(),
        1,
        "rm kept no data disk: {:?}",
        project.vm_states()
    );
    assert!(
        !disks[0].join("state.json").exists(),
        "rm kept the runtime state in {}",
        disks[0].display()
    );
    let log = std::fs::read_to_string(project.home.path().join("compose.log")).unwrap();
    assert!(
        log.contains("a container added again as sandbox-vm-worker boots with it"),
        "rm did not say where the data stayed:\n{}",
        project.compose_log_tail()
    );

    // Added again under the same key, it boots on that disk.
    let accepted = project.compose_call(
        "compose::add",
        json!({ "workers": [{
            "worker": "path://./sandbox-vm-worker",
            "start_after": ["sandbox-libkrun"],
            "scripts": { "build": "iii call sandbox::build", "run": "iii call sandbox::start" },
        }] }),
        LONG,
    );
    project.finish("compose::add", &accepted);
    project.wait_ready("sandbox-vm-worker", FIRST_UP);
    let again = wait_for(SHORT, "sandbox-vm-worker::kept", || kept(&project).ok());
    assert_eq!(again, "written before rm");

    // With prune, everything goes.
    project.remove("sandbox-vm-worker", true);
    let left = project.vm_states();
    assert!(
        left.is_empty(),
        "rm with prune left VM state behind: {left:?}"
    );
    project.shutdown();
}

/// Set on the fake adapter's container; the fixtures do nothing without their
/// variable, since `--ignored` runs them too.
const FAKE_ADAPTER: &str = "FAKE_ADAPTER";
const FAKE_GUEST: &str = "FAKE_GUEST";
/// Set beside [`FAKE_ADAPTER`]: the fake adapter also announces `worker.mounts`.
const FAKE_ADAPTER_MOUNTS: &str = "FAKE_ADAPTER_MOUNTS";
/// In the fake adapter's working directory: one JSON object per call it answered.
const FAKE_ADAPTER_CALLS: &str = "calls.jsonl";
/// The image id the fake adapter's builds report.
const FAKE_BUILD_ID: &str = "sha256:fake";

/// The build `iii call sandbox::build` would have left for `guests`, so their run finds one and no
/// first build runs (spec 5.2): `build.json` and the image beside it.
fn seed_builds(root: &std::path::Path, guests: &[&str]) {
    for guest in guests {
        let dir = root.join(".iii/build").join(guest);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("image.erofs"), "fake image").unwrap();
        std::fs::write(dir.join("image.id"), FAKE_BUILD_ID).unwrap();
        let record = json!({
            "schema": 1,
            "container": guest,
            "source": { "kind": "path", "dir": format!("./{guest}") },
            "command": "iii call sandbox::build",
            "dependency_files": {},
            "image": {
                "file": "image.erofs",
                "build_id": FAKE_BUILD_ID,
                "base_image": {
                    "declared": "python",
                    "reference": "docker.io/iiidev/python:latest",
                    "digest": null
                },
                "adapter": { "name": "sandbox-libkrun", "version": "0.5.0" },
                "contract": { "major": 1, "minor": 4 }
            },
            "built_at": "2026-11-10T00:00:00Z"
        });
        std::fs::write(dir.join("build.json"), record.to_string()).unwrap();
    }
}

fn this_test_binary_runs(fixture: &str) -> [String; 5] {
    [
        std::env::current_exe().unwrap().display().to_string(),
        "--ignored".into(),
        "--exact".into(),
        fixture.into(),
        "--nocapture".into(),
    ]
}

/// A contract 1.2 adapter whose "VM" is a process of this test binary. It records
/// which token each call came with, as the real one would refuse a wrong one.
#[test]
#[ignore = "subprocess fixture of a_path_worker_runs_its_own_vm_through_iii_sandbox_run"]
fn fake_adapter() {
    use std::{
        io::Write,
        sync::{Arc, Mutex},
    };

    use iii_sandbox_contract::{
        AdapterInfo, ContractVersion, FEATURE_BINARY, FEATURE_BUILD, FEATURE_LEASE,
        FEATURE_LOGS_FROM_END, FEATURE_MOUNTS, FEATURE_PRUNE, FEATURE_SCOPED_AUTH,
        SandboxErrorCode, scoped_auth_matches,
    };
    use iii_sdk::RegisterFunction;

    if std::env::var_os(FAKE_ADAPTER).is_none() {
        return;
    }
    let iii = iii_sdk::register_worker(
        &std::env::var("III_URL").unwrap(),
        iii_sdk::InitOptions::default(),
    );
    let project = std::env::var("III_SANDBOX_WORKER_TOKEN").unwrap();
    // The last boot, and the state key it was for.
    let guest: Arc<Mutex<Option<(String, Child)>>> = Arc::default();
    let instance = Arc::new(Mutex::new(0_u64));
    // A call by `vm_id` carries no state key: the one the VM was booted with stands in.
    let state_key = Arc::new(Mutex::new(String::new()));

    // As the real adapter names its live boot: an S502 or S503 carries it in `fix`.
    fn refused(code: SandboxErrorCode, instance: u64) -> iii_sdk::Error {
        let fix = json!({ "vm_id": "v", "instance": instance });
        let payload = iii_sandbox_contract::error_payload(code, "refused", Some(fix), None);
        iii_sdk::Error::Handler(payload.to_string())
    }

    type Answer =
        fn(&Value, &Mutex<Option<(String, Child)>>, &Mutex<u64>) -> Result<Value, iii_sdk::Error>;
    let handlers: [(&str, Answer); 6] = [
        ("worker::prepare", |_, _, _| Ok(json!({}))),
        // The image is a file named as the real one, its id written last (spec 6.2).
        ("worker::build", |request, _, _| {
            let output = std::path::Path::new(request["output_dir"].as_str().unwrap());
            std::fs::create_dir_all(output).unwrap();
            std::fs::write(output.join("image.erofs"), "fake image").unwrap();
            std::fs::write(output.join("image.id"), FAKE_BUILD_ID).unwrap();
            Ok(json!({
                "build_id": FAKE_BUILD_ID,
                "base_image": { "reference": "docker.io/iiidev/python:latest" },
                "built_at_ms": 0,
            }))
        }),
        ("worker::start", |request, guest, instance| {
            let state_key = request["state_key"].as_str().unwrap();
            if matches!(&*guest.lock().unwrap(), Some((booted, _)) if booted == state_key) {
                return Err(refused(SandboxErrorCode::S502, *instance.lock().unwrap()));
            }
            let [program, args @ ..] = this_test_binary_runs("fake_guest");
            let env = request["env"].as_object().unwrap();
            let child = Command::new(program)
                .args(args)
                .env_clear()
                .envs(env.iter().map(|(k, v)| (k, v.as_str().unwrap())))
                .env("III_URL", request["engine_url"].as_str().unwrap())
                .env("III_WORKER_NAME", request["worker_name"].as_str().unwrap())
                .env(FAKE_GUEST, "1")
                .spawn()
                .unwrap();
            *guest.lock().unwrap() = Some((state_key.to_string(), child));
            let mut instance = instance.lock().unwrap();
            *instance += 1;
            Ok(json!({ "vm_id": "v", "instance": *instance }))
        }),
        ("worker::status", |request, guest, instance| {
            let instance = *instance.lock().unwrap();
            // Instance 0 is no boot: Compose asks for it to learn the live one.
            if request["instance"] == 0 && instance > 0 {
                return Err(refused(SandboxErrorCode::S503, instance));
            }
            Ok(fake_status(instance, guest.lock().unwrap().is_some()))
        }),
        ("worker::stop", |_, guest, instance| {
            if let Some((_, mut child)) = guest.lock().unwrap().take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            Ok(fake_status(*instance.lock().unwrap(), false))
        }),
        ("worker::destroy", |_, guest, instance| {
            if guest.lock().unwrap().is_some() {
                return Err(refused(SandboxErrorCode::S502, *instance.lock().unwrap()));
            }
            Ok(json!({ "destroyed": true }))
        }),
    ];
    for (suffix, answer) in handlers {
        let (project, guest, instance, state_key) = (
            project.clone(),
            guest.clone(),
            instance.clone(),
            state_key.clone(),
        );
        iii.register_function(
            format!("sandbox-libkrun::{suffix}"),
            RegisterFunction::new(
                move |request: Value, _: Option<Value>| -> Result<Value, iii_sdk::Error> {
                    let mut state = state_key.lock().unwrap();
                    if let Some(key) = request["state_key"].as_str() {
                        key.clone_into(&mut state);
                    }
                    let auth = request["auth"].as_str().unwrap_or_default();
                    let token = if auth == project {
                        "project"
                    } else if scoped_auth_matches(&project, &state, auth) {
                        "scoped"
                    } else {
                        "other"
                    };
                    let mut calls = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(FAKE_ADAPTER_CALLS)
                        .unwrap();
                    let call = json!({ "function": suffix, "token": token, "request": request });
                    writeln!(calls, "{call}").unwrap();
                    answer(&request, &guest, &instance)
                },
            ),
        );
    }
    // As the real one: a stream that opens now and stays open until the VM has ended.
    let client = iii.clone();
    iii.register_function(
        "sandbox-libkrun::worker::logs",
        RegisterFunction::new_async(move |request: Value| {
            let (client, guest) = (client.clone(), guest.clone());
            async move {
                let log: iii_sdk::OutputStream =
                    serde_json::from_value(request["channel"].clone())?;
                log.bind(&client).keep_open();
                log.write(&[]).await?;
                tokio::spawn(async move {
                    while guest.lock().unwrap().is_some() {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    let _ = log.close().await;
                });
                Ok::<_, iii_sdk::Error>(json!({}))
            }
        }),
    );
    let mut features = [
        FEATURE_SCOPED_AUTH,
        FEATURE_LEASE,
        FEATURE_LOGS_FROM_END,
        FEATURE_BUILD,
        FEATURE_BINARY,
        FEATURE_PRUNE,
    ]
    .map(str::to_string)
    .to_vec();
    if std::env::var_os(FAKE_ADAPTER_MOUNTS).is_some() {
        features.push(FEATURE_MOUNTS.to_string());
    }
    iii.register_function(
        "sandbox-libkrun::adapter::info",
        RegisterFunction::new(
            move |_: Value, _: Option<Value>| -> Result<Value, iii_sdk::Error> {
                Ok(serde_json::to_value(AdapterInfo {
                    adapter: "sandbox-libkrun".into(),
                    adapter_version: "0.5.0".into(),
                    contract: ContractVersion::CURRENT,
                    features: features.clone(),
                    boundaries: None,
                    seal_limits: None,
                    seal_unavailable: None,
                    seal_vm_unavailable: None,
                })?)
            },
        ),
    );
    std::thread::sleep(Duration::from_secs(600));
}

fn fake_status(instance: u64, running: bool) -> Value {
    json!({
        "vm_id": "v",
        "instance": instance,
        "state": if running { "running" } else { "stopped" },
        "started_at_ms": 0,
    })
}

/// The guest: registers as the worker the adapter was told to boot, and goes when
/// the adapter does, as a VM on its lifeline would.
#[test]
#[ignore = "subprocess fixture of a_path_worker_runs_its_own_vm_through_iii_sandbox_run"]
fn fake_guest() {
    if std::env::var_os(FAKE_GUEST).is_none() {
        return;
    }
    let iii = iii_sdk::register_worker(
        &std::env::var("III_URL").unwrap(),
        iii_sdk::InitOptions::default(),
    );
    // Registered under its container's name, it answers `<container>::alive`. A guest refused
    // that name (WORKER_NAMESPACE_CONFLICT, as when the `iii call` that boots it held it)
    // answers nothing. It answers after the payload's `ms`.
    let name = std::env::var("III_WORKER_NAME").unwrap();
    iii.register_function(
        format!("{name}::alive"),
        iii_sdk::RegisterFunction::new_async(|input: Value| async move {
            let ms = input["ms"].as_u64().unwrap_or_default();
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let dir = std::env::current_dir().unwrap();
            Ok::<_, iii_sdk::Error>(json!({ "pid": std::process::id(), "dir": dir }))
        }),
    );
    let adapter = std::os::unix::process::parent_id();
    while std::os::unix::process::parent_id() == adapter {
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn write_fake_adapter_and_guests(root: &std::path::Path, guests: &[&str]) {
    std::fs::create_dir(root.join("adapter")).unwrap();
    std::fs::write(
        root.join("adapter/iii.worker.yaml"),
        format!(
            "name: sandbox-libkrun\nscripts:\n  start: {}\n",
            this_test_binary_runs("fake_adapter").join(" ")
        ),
    )
    .unwrap();
    for guest in guests {
        std::fs::create_dir(root.join(guest)).unwrap();
        std::fs::write(
            root.join(guest).join("iii.worker.yaml"),
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        )
        .unwrap();
    }
}

/// The calls the fake adapter under `root` answered, of `function`.
fn fake_adapter_calls(root: &std::path::Path, function: &str) -> Vec<Value> {
    std::fs::read_to_string(root.join("adapter").join(FAKE_ADAPTER_CALLS))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|call| call["function"] == function)
        .collect()
}

/// A SIGKILL of the command ends its `iii call`, so `sandbox::start` sees its caller leave and
/// stops the VM with the VM's own token; the policy's next command boots it again (or, finding
/// it still stopping, reattaches and boots again in the same call): one attempt per crash.
#[test]
#[serial_test::serial(sandbox_vm)]
fn a_killed_iii_call_stops_its_vm_and_the_restart_boots_it_again() {
    for policy in ["always", "on-failure"] {
        let mut project = Project::declaring(&format!(
            "  sandbox-libkrun:\n    worker: path://./adapter\n    environment: {{{FAKE_ADAPTER}: '1'}}\n  app:\n    worker: path://./app\n    start_after: [sandbox-libkrun]\n    restart: {policy}\n    scripts: {{build: iii call sandbox::build, run: iii call sandbox::start}}\n",
        ));
        let root = project.dir.path().to_path_buf();
        write_fake_adapter_and_guests(&root, &["app"]);
        seed_builds(&root, &["app"]);
        project.start();
        project.wait_ready("sandbox-libkrun", SHORT);
        project.wait_ready("app", SHORT);

        for crash in 1..=3 {
            project.kill_command("app", "ready");
            wait_for(SHORT, "the killed command's worker::stop", || {
                (fake_adapter_calls(&root, "worker::stop").len() == crash).then_some(())
            });
            wait_for(SHORT, "the next command's worker::start", || {
                (fake_adapter_calls(&root, "worker::start").len() > crash).then_some(())
            });
        }
        let log = std::fs::read_to_string(project.home.path().join("compose.log")).unwrap();
        assert!(log.contains("(attempt 3 of 5)"), "{log}");
        assert!(!log.contains("(attempt 4 of 5)"), "{log}");
        assert!(!log.contains("CONTAINER_NAME_TAKEN"), "{log}");
        let stops = fake_adapter_calls(&root, "worker::stop");
        assert_eq!(stops.len(), 3, "{stops:?}");
        assert!(
            stops.iter().all(|stop| stop["token"] == "scoped"),
            "{stops:?}"
        );

        project.shutdown();
    }
}

/// With no policy, a killed command's VM is stopped by its call, an operator's `up` boots it
/// again, and a `remove` after a second kill finds it stopped and destroys its state at once.
#[test]
#[serial_test::serial(sandbox_vm)]
fn an_up_or_a_remove_after_a_killed_iii_call_settles_its_vm() {
    let mut project = Project::declaring(&format!(
        "  sandbox-libkrun:\n    worker: path://./adapter\n    environment: {{{FAKE_ADAPTER}: '1'}}\n  app:\n    worker: path://./app\n    start_after: [sandbox-libkrun]\n    scripts: {{build: iii call sandbox::build, run: iii call sandbox::start}}\n",
    ));
    let root = project.dir.path().to_path_buf();
    write_fake_adapter_and_guests(&root, &["app"]);
    seed_builds(&root, &["app"]);
    project.start();
    project.wait_ready("sandbox-libkrun", SHORT);
    project.wait_ready("app", SHORT);

    let stopped = |count: usize| {
        wait_for(SHORT, "the killed command's worker::stop", || {
            (fake_adapter_calls(&root, "worker::stop").len() == count).then_some(())
        })
    };
    project.kill_command("app", "failed");
    stopped(1);
    let up = project.compose_call("compose::up", json!({}), SHORT);
    assert_eq!(up["status"], "ok", "{up}");
    assert_eq!(up.get("not_required_failures"), None, "{up}");
    project.wait_ready("app", SHORT);
    wait_for(SHORT, "the command's worker::start", || {
        (fake_adapter_calls(&root, "worker::start").len() >= 2).then_some(())
    });

    project.kill_command("app", "failed");
    stopped(2);
    project.remove("app", true);
    let destroys = fake_adapter_calls(&root, "worker::destroy");
    assert_eq!(destroys.len(), 1, "{destroys:?}");
    // Asked to prune, the destroy says so (spec 8.2).
    assert_eq!(destroys[0]["request"]["prune"], true, "{destroys:?}");
    // Every stop came from a killed command's own call, with the VM's own token.
    let stops = fake_adapter_calls(&root, "worker::stop");
    assert_eq!(stops.len(), 2, "{stops:?}");
    assert!(
        stops.iter().all(|stop| stop["token"] == "scoped"),
        "{stops:?}"
    );

    project.shutdown();
}

/// Every `iii call sandbox::start` holds its own engine connection, so one does not keep
/// another from registering.
#[test]
#[serial_test::serial(sandbox_vm)]
fn two_path_workers_each_run_their_own_vm() {
    let mut project = Project::declaring(&format!(
        "  sandbox-libkrun:\n    worker: path://./adapter\n    environment: {{{FAKE_ADAPTER}: '1'}}\n  app:\n    worker: path://./app\n    start_after: [sandbox-libkrun]\n    scripts: {{build: iii call sandbox::build, run: iii call sandbox::start}}\n  app2:\n    worker: path://./app2\n    start_after: [sandbox-libkrun]\n    scripts: {{build: iii call sandbox::build, run: iii call sandbox::start}}\n",
    ));
    write_fake_adapter_and_guests(project.dir.path(), &["app", "app2"]);
    seed_builds(project.dir.path(), &["app", "app2"]);

    project.start();
    project.wait_ready("sandbox-libkrun", SHORT);
    project.wait_ready("app", SHORT);
    project.wait_ready("app2", SHORT);

    project.shutdown();
}

#[test]
#[serial_test::serial(sandbox_vm)]
fn a_path_worker_runs_its_own_vm_through_iii_sandbox_run() {
    let mut project = Project::declaring(&format!(
        "  sandbox-libkrun:\n    worker: path://./adapter\n    environment: {{{FAKE_ADAPTER}: '1'}}\n  app:\n    worker: path://./app\n    start_after: [sandbox-libkrun]\n    environment: {{APP_VAR: hello}}\n    scripts: {{build: iii call sandbox::build, run: iii call sandbox::start}}\n",
    ));
    let root = project.dir.path().to_path_buf();
    write_fake_adapter_and_guests(&root, &["app"]);
    seed_builds(&root, &["app"]);
    let calls = |function: &str| fake_adapter_calls(&root, function);

    project.start();
    project.wait_ready("sandbox-libkrun", SHORT);
    project.wait_ready("app", SHORT);
    // `ready` is the guest's own registration, not that of the `iii call` that boots it.
    let alive = wait_for(SHORT, "app::alive answered by the guest", || {
        project
            .call(Some(NAMESPACE), "app::alive", json!({}), SHORT)
            .ok()
    });
    assert!(alive["pid"].is_u64(), "{alive}");

    let started = calls("worker::start");
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0]["token"], "scoped");
    let request = &started[0]["request"];
    assert_eq!(request["worker_name"], "app");
    assert_eq!(request["source"]["kind"], "local");
    // Compose boots no VM of its own, and prepares none (spec 7.6): whatever reaches the
    // adapter about this VM comes from `iii call sandbox::start`, with the VM's own token.
    for prepared in calls("worker::prepare") {
        assert_eq!(prepared["token"], "scoped", "{prepared}");
    }
    assert_eq!(calls("worker::build"), Vec::<Value>::new());
    let env = request["env"].as_object().unwrap();
    assert_eq!(env["APP_VAR"], "hello");
    assert_eq!(env["III_NAMESPACE"], NAMESPACE);
    // The reserved contract the guest reads still reaches it (spec 9.4).
    assert_eq!(env["III_WORKER_NAME"], "app");
    assert!(
        env["III_COMPOSE_FILE"]
            .as_str()
            .unwrap()
            .ends_with("worker-compose.yaml")
    );
    // What `iii call sandbox::build` and `iii call sandbox::start` read never does (spec 8.3).
    for host_only in [
        "III_SANDBOX_TOKEN",
        "III_SANDBOX_WORKER_TOKEN",
        "III_URL",
        "HOME",
        "III_BUILD_DIR",
        "III_BUILD_TIMEOUT_MS",
        "III_BUILD_COMPOSE_FILE",
        "III_CALL_DEFAULTS",
    ] {
        assert!(
            !env.contains_key(host_only),
            "{host_only} reached the guest"
        );
    }

    // The adapter's restart takes the VM with it, so the container follows.
    let restarted = project.compose_call(
        "compose::restart",
        json!({ "worker": "sandbox-libkrun" }),
        LONG,
    );
    assert_eq!(restarted["affected_workers"], json!(["app"]), "{restarted}");
    project.wait_ready("app", SHORT);
    assert_eq!(calls("worker::start").len(), 2);

    // A stop reaches the VM through the command's SIGTERM, with its own token.
    let stops = calls("worker::stop").len();
    project.down();
    let stopped = calls("worker::stop");
    assert_eq!(stopped.len(), stops + 1, "{stopped:?}");
    assert_eq!(stopped[stops]["token"], "scoped");

    // Removing the container still removes its VM state, and keeps its data: the destroy sends
    // no `prune`, once the adapter said it has `worker.prune` (spec 7.2, 8.2).
    project.up_again("app");
    project.remove("app", false);
    let destroyed = calls("worker::destroy");
    assert_eq!(destroyed.len(), 1, "{destroyed:?}");
    assert_eq!(destroyed[0]["token"], "project");
    assert_eq!(destroyed[0]["request"]["state_key"], request["state_key"]);
    assert_eq!(destroyed[0]["request"].get("prune"), None, "{destroyed:?}");

    project.shutdown();
}

/// A project with `worker-clients/` mounts it in its VM, read-only at `/worker-clients`. With an
/// adapter that lacks `worker.mounts`, the container fails with a clear error instead of booting
/// without the folder.
#[test]
#[serial_test::serial(sandbox_vm)]
fn a_project_with_worker_clients_mounts_it_in_its_vms() {
    for mounts in [true, false] {
        let adapter_env = if mounts {
            format!("{{{FAKE_ADAPTER}: '1', {FAKE_ADAPTER_MOUNTS}: '1'}}")
        } else {
            format!("{{{FAKE_ADAPTER}: '1'}}")
        };
        let mut project = Project::declaring(&format!(
            "  sandbox-libkrun:\n    worker: path://./adapter\n    environment: {adapter_env}\n  app:\n    worker: path://./app\n    start_after: [sandbox-libkrun]\n    scripts: {{build: iii call sandbox::build, run: iii call sandbox::start}}\n",
        ));
        let root = project.dir.path().to_path_buf();
        write_fake_adapter_and_guests(&root, &["app"]);
        seed_builds(&root, &["app"]);
        std::fs::create_dir_all(root.join("worker-clients/javascript")).unwrap();
        project.start();
        project.wait_ready("sandbox-libkrun", SHORT);

        if mounts {
            project.wait_ready("app", SHORT);
            let started = fake_adapter_calls(&root, "worker::start");
            let clients = std::fs::canonicalize(&root).unwrap().join("worker-clients");
            assert_eq!(
                started[0]["request"]["mounts"],
                json!([{ "host_path": clients, "guest_path": "/worker-clients", "read_only": true }]),
                "{started:?}"
            );
        } else {
            wait_for(SHORT, "app to fail", || {
                (project.state("app").as_deref() == Some("failed")).then_some(())
            });
            assert_eq!(
                fake_adapter_calls(&root, "worker::start"),
                Vec::<Value>::new()
            );
            let logs = iii_bin()
                .current_dir(&root)
                .env("HOME", project.home.path())
                .args(["compose", "logs", "--namespace", NAMESPACE, "app"])
                .output()
                .unwrap();
            let logs = String::from_utf8_lossy(&logs.stdout).into_owned()
                + &String::from_utf8_lossy(&logs.stderr);
            assert!(logs.contains("SANDBOX_MOUNTS_UNSUPPORTED"), "{logs}");
            assert!(logs.contains("does not support worker.mounts"), "{logs}");
        }
        project.shutdown();
    }
}

/// A 0.26 file: its first `up` writes the explicit VM mode, builds through `worker::build` with
/// the VM's own token before the run, which boots that build, and destroys nothing (spec 7.3).
#[test]
#[serial_test::serial(sandbox_vm)]
fn a_026_project_is_migrated_and_built_on_its_first_up() {
    let mut project = Project::declaring(&format!(
        "  sandbox-libkrun:\n    worker: path://./adapter\n    environment: {{{FAKE_ADAPTER}: '1'}}\n  app:\n    worker: path://./app\n",
    ));
    let root = project.dir.path().to_path_buf();
    write_fake_adapter_and_guests(&root, &["app"]);
    let calls = |function: &str| fake_adapter_calls(&root, function);

    project.start();
    project.wait_ready("sandbox-libkrun", SHORT);
    project.wait_ready("app", SHORT);

    let file = std::fs::read_to_string(&project.file).unwrap();
    assert!(
        file.contains(
            "  app:\n    worker: path://./app\n    start_after: [sandbox-libkrun]\n    scripts:\n      build: iii call sandbox::build worker=app\n      run: iii call sandbox::start worker=app\n"
        ),
        "{file}"
    );
    let built = calls("worker::build");
    assert_eq!(built.len(), 1, "{built:?}");
    assert_eq!(built[0]["token"], "scoped");
    assert!(root.join(".iii/build/app/build.json").exists());
    let started = calls("worker::start");
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0]["request"]["build"]["build_id"], FAKE_BUILD_ID);
    assert_eq!(calls("worker::destroy"), Vec::<Value>::new());

    // A restart runs it again, and builds nothing.
    let restarted = project.compose_call("compose::restart", json!({ "worker": "app" }), LONG);
    assert_eq!(restarted["status"], "ok", "{restarted}");
    assert_eq!(calls("worker::build").len(), 1);
    project.shutdown();
}
