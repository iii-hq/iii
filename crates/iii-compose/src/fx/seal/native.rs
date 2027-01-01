// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! A sealed run with no VM: a worker of the iii language, as a process of this host.
//!
//! Its compiler leaves no way around the places that the source names, and its runtime has the
//! system hold the process to them (Landlock and seccomp) before its own code runs. So the seal
//! needs no adapter, on one condition: the program is what the compiler made of a source, and not
//! a file that somebody put there.
//!
//! ```text
//!  iiic build ─► build/<worker>, interface.json ─► .iii/lang/built/<sha256 of the program>
//!  start: build/<worker> ─► a copy that only Compose has ─► its sha256 is in there,
//!         with the sha256 of the interface ─► the copy runs, held to the compiled seal
//! ```
//!
//! No seal grants `.iii` ([`super::protect`]), so no sealed worker writes what was built. The
//! process gets the seal in `III_HOLD_TO`: it may ask for less than that, and never for more. It
//! ends when the system can not hold it, and when Compose goes.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use futures::future::BoxFuture;
use iii_sandbox_contract::{
    SealBoundary, SealMount, SealMountKind, SealRun, State, WORKER_SEAL_EVENTS,
    WORKER_START_SEALED, WORKER_STATUS, WORKER_STOP, WorkerSealEventsRequest,
    WorkerSealEventsResponse, WorkerSource, WorkerStartSealedRequest, WorkerStartSealedResponse,
    WorkerStatus, WorkerStopRequest,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;

use super::checks::{NEEDS_VM, Refusal, START_REFUSED};
use super::run::{CallError, ClientTransport, SealTransport};
use crate::config::{Container, WorkerSource as ContainerSource};
use crate::fx::lock;
use crate::logs::LogSink;

/// Where the compiler says what it built, in the folder of the project.
const BUILT: &str = ".iii/lang/built";

/// What the name of a run starts with. An adapter names a VM another way.
const PROCESS: &str = "process-";

/// Whether a sealed container runs as a process: one from a folder, with no script of its own. A
/// script could run anything.
pub(crate) fn wanted(container: &Container) -> bool {
    let scripts = &container.scripts;
    container.fx.sealed
        && matches!(container.worker, ContainerSource::Path { .. })
        && [
            &scripts.build,
            &scripts.pre_run,
            &scripts.run,
            &scripts.post_run,
        ]
        .into_iter()
        .all(Option::is_none)
}

/// The grants that one process takes: as many as its interface names.
pub(crate) fn limits() -> iii_sandbox_contract::SealLimits {
    iii_sandbox_contract::SealLimits {
        files: None,
        folders: None,
        mixed: true,
        writable_folders: true,
    }
}

/// What the compiler says of one program.
#[derive(Deserialize)]
struct Built {
    worker: String,
    /// The sha256 of its `interface.json`.
    interface: String,
    /// The sha256 of the source and the compiler that it came from.
    #[serde(default)]
    key: String,
    /// Signed with the token of the user ([`crate::fx::proof`]).
    #[serde(default)]
    proof: String,
}

/// The program of a sealed run.
pub struct Program {
    /// A copy that only Compose has.
    file: PathBuf,
    /// The addresses that it listens on, as its interface says.
    listen: Vec<String>,
}

/// A worker that the compiler made of a source, as it is in its folder.
pub(crate) struct Made {
    program: Vec<u8>,
    interface: Vec<u8>,
}

/// The program in `folder` with the interface that is there now, when the compiler of this user says
/// that it made the two.
pub(crate) fn made(folder: &Path, project: &Path) -> Result<Made, Refusal> {
    let needs = |why: String| {
        Refusal::new(
            NEEDS_VM,
            format!(
                "{why}. Only a worker of the iii language that `iiic build` or `lang::build` made \
                 in this project runs sealed as a process; any other needs a VM: scripts.build \
                 `iii call sandbox::build` and scripts.run `iii call sandbox::start`"
            ),
        )
    };
    let read = |path: PathBuf| {
        std::fs::read(&path).map_err(|error| needs(format!("{}: {error}", path.display())))
    };
    let manifest = read(folder.join("iii.worker.yaml"))?;
    let name = serde_yaml::from_slice::<serde_yaml::Value>(&manifest)
        .ok()
        .and_then(|manifest| manifest.get("name")?.as_str().map(str::to_owned))
        .filter(|name| !name.is_empty() && !name.contains(['/', '\\']))
        .ok_or_else(|| needs("its iii.worker.yaml has no name".into()))?;
    let bytes = read(folder.join("build").join(&name))?;
    let interface = read(folder.join("interface.json"))?;
    let sum = crate::fx::proof::sha256(&bytes);
    let built: Built = std::fs::read(project.join(BUILT).join(&sum))
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .ok_or_else(|| {
            needs(format!(
                "no compiler of this project says that it made build/{name} (sha256 {sum})"
            ))
        })?;
    if !crate::fx::proof::is_compiled(
        &built.worker,
        &built.interface,
        &built.key,
        &sum,
        &built.proof,
    ) {
        return Err(needs(format!(
            "what says that the compiler made build/{name} is not signed by you"
        )));
    }
    if built.worker != name || built.interface != crate::fx::proof::sha256(&interface) {
        return Err(needs(format!(
            "build/{name} was made with another interface.json than the one that is there now"
        )));
    }
    Ok(Made {
        program: bytes,
        interface,
    })
}

/// The program of a sealed run: that of the worker in `folder`, when [`made`] says so.
pub(crate) fn program(
    folder: &Path,
    project: &Path,
    state_dir: &Path,
    key: &str,
) -> Result<Program, Refusal> {
    let Made {
        program: bytes,
        interface,
    } = made(folder, project)?;
    let broken = |error: std::io::Error| {
        Refusal::new(
            START_REFUSED,
            format!("cannot keep a copy of the program: {error}"),
        )
    };
    // The bytes that were looked at are the ones that run, whatever is written there meanwhile.
    let kept = state_dir.join("sealed").join(key);
    // What a Compose that was killed left. The run before this one has ended.
    let _ = std::fs::remove_dir_all(&kept);
    std::fs::create_dir_all(&kept).map_err(broken)?;
    let file = kept.join(uuid::Uuid::new_v4().simple().to_string());
    write_program(&file, &bytes).map_err(broken)?;
    let interface: Value = serde_json::from_slice(&interface).map_err(|error| {
        Refusal::new(
            NEEDS_VM,
            format!("its interface.json does not read: {error}"),
        )
    })?;
    let listen = interface["places"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|place| Some(place["place"]["listen"].as_str()?.to_owned()))
        .collect();
    Ok(Program { file, listen })
}

/// Ends the process `vm_id` of an earlier Compose, if it still runs one of the programs that only
/// Compose has. `true` when it has ended; `false` for a VM, which its adapter ends.
pub(crate) fn end_left(state_dir: &Path, vm_id: &str) -> bool {
    let Some(pid) = vm_id
        .strip_prefix(PROCESS)
        .and_then(|pid| pid.parse::<u32>().ok())
        .filter(|pid| *pid > 1)
    else {
        return false;
    };
    let kept = state_dir.join("sealed");
    let kept = kept.canonicalize().unwrap_or(kept);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while program_of(pid).is_some_and(|program| program.starts_with(&kept)) {
        if std::time::Instant::now() > deadline {
            return false;
        }
        signal(pid, true);
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// The file that a process runs. `None` for one that ended, and for one of another user.
#[cfg(target_os = "linux")]
fn program_of(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}
#[cfg(not(target_os = "linux"))]
fn program_of(pid: u32) -> Option<PathBuf> {
    let output = std::process::Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let program = String::from_utf8(output.stdout).ok()?;
    let program = program.trim();
    (!program.is_empty()).then(|| PathBuf::from(program))
}

/// The folders of its own that a worker writes in are there from its first start. Only in the
/// project: one that is somewhere else is there, or the seal is refused.
pub(crate) fn make_folders(mounts: &[SealMount], project: &Path) {
    for mount in mounts {
        let path = Path::new(&mount.host_path);
        if !mount.read_only
            && mount.kind == SealMountKind::Directory
            && path.starts_with(project)
            && !path.exists()
        {
            // The check that each grant exists says what is missing.
            let _ = std::fs::create_dir_all(path);
        }
    }
}

fn write_program(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o500);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)
}

/// A source that no adapter reads: the program is a file of Compose.
pub(crate) fn source(folder: &Path) -> WorkerSource {
    WorkerSource::Local {
        host_path: folder.to_string_lossy().into_owned(),
        run_override: None,
    }
}

/// What the process is held to, a line for each: `rw <path>`, `ro <path>`, `net <host> <port>` and
/// `listen <address>`. A path with a line end in it stays out.
fn hold_to(request: &WorkerStartSealedRequest, listen: &[String]) -> String {
    let mut text = String::new();
    for mount in &request.seal.mounts {
        if !mount.host_path.contains('\n') {
            let way = if mount.read_only { "ro" } else { "rw" };
            let _ = writeln!(text, "{way} {}", mount.host_path);
        }
    }
    for to in &request.seal.network {
        if to.host.as_str() != iii_sandbox_contract::SEALED_ENGINE_GATEWAY {
            let _ = writeln!(text, "net {} {}", to.host.as_str(), to.port);
        }
    }
    for address in listen.iter().filter(|address| !address.contains('\n')) {
        let _ = writeln!(text, "listen {address}");
    }
    text
}

/// The process of one run, and the end that it had.
struct Process {
    pid: u32,
    run: SealRun,
    started_at_ms: u64,
    /// Set by a stop: an end after it is no end of its own.
    stopped: bool,
    end: watch::Receiver<Option<ExitStatus>>,
}

/// The [`SealTransport`] of a run as a process: Compose does what an adapter does for a VM.
pub(crate) struct NativeTransport {
    engine: ClientTransport,
    program: Program,
    project: PathBuf,
    logs: LogSink,
    process: StdMutex<Option<Process>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

fn refused(message: impl Into<String>) -> CallError {
    CallError {
        code: None,
        message: message.into(),
        transient: false,
    }
}

impl NativeTransport {
    pub(crate) fn new(
        engine: ClientTransport,
        program: Program,
        project: PathBuf,
        logs: LogSink,
    ) -> Self {
        Self {
            engine,
            program,
            project,
            logs,
            process: StdMutex::new(None),
        }
    }

    fn start(&self, request: WorkerStartSealedRequest) -> Result<Value, CallError> {
        let mut env: BTreeMap<String, String> = request.env.clone();
        env.extend([
            ("III_URL".to_owned(), request.engine_url.clone()),
            ("III_WORKER_NAME".to_owned(), request.worker_name.clone()),
            ("III_HOLD".to_owned(), "required".to_owned()),
            (
                "III_HOLD_TO".to_owned(),
                hold_to(&request, &self.program.listen),
            ),
        ]);
        let mut command = tokio::process::Command::new(&self.program.file);
        command
            .env_clear()
            .envs(&env)
            .current_dir(&self.project)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|error| refused(format!("the program does not start: {error}")))?;
        let pid = child.id().ok_or_else(|| refused("it ended at once"))?;
        self.logs.capture(child.stdout.take(), child.stderr.take());
        let (told, end) = watch::channel(None);
        iii_compose_base::task::spawn(async move {
            let status = child
                .wait()
                .await
                .unwrap_or_else(|_| crate::sandbox::vm_exit(Some(1), None));
            let _ = told.send(Some(status));
        });
        let run = SealRun {
            vm_id: format!("{PROCESS}{pid}"),
            instance: NonZeroU64::MIN,
            seal_id: request.seal.seal_id.clone(),
        };
        *lock(&self.process) = Some(Process {
            pid,
            run: run.clone(),
            started_at_ms: now_ms(),
            stopped: false,
            end,
        });
        serde_json::to_value(WorkerStartSealedResponse {
            run,
            boundary: SealBoundary::Process,
        })
        .map_err(|error| refused(error.to_string()))
    }

    fn status(&self) -> Result<WorkerStatus, CallError> {
        let process = lock(&self.process);
        let process = process.as_ref().ok_or_else(|| refused("nothing runs"))?;
        let end = *process.end.borrow();
        #[cfg(unix)]
        let signal = end
            .as_ref()
            .and_then(std::os::unix::process::ExitStatusExt::signal);
        #[cfg(not(unix))]
        let signal = None;
        Ok(WorkerStatus {
            vm_id: process.run.vm_id.clone(),
            instance: process.run.instance.get(),
            state: match (end, process.stopped) {
                (None, _) => State::Running,
                (Some(_), true) => State::Stopped,
                (Some(_), false) => State::Exited,
            },
            exit_code: end.and_then(|end| end.code()),
            signal,
            started_at_ms: process.started_at_ms,
            ended_at_ms: end.map(|_| now_ms()),
            end_reason: None,
        })
    }

    async fn stop(&self, grace: Duration) -> Result<WorkerStatus, CallError> {
        let (pid, mut end) = {
            let mut process = lock(&self.process);
            let process = process.as_mut().ok_or_else(|| refused("nothing runs"))?;
            process.stopped = process.end.borrow().is_none();
            (process.pid, process.end.clone())
        };
        for (hard, wait) in [(false, grace), (true, Duration::from_secs(10))] {
            if end.borrow().is_some() {
                break;
            }
            signal(pid, hard);
            let _ = tokio::time::timeout(wait, end.wait_for(Option::is_some)).await;
        }
        self.status()
    }
}

impl Drop for NativeTransport {
    fn drop(&mut self) {
        if let Some(process) = lock(&self.process).as_ref()
            && process.end.borrow().is_none()
        {
            signal(process.pid, true);
        }
        let _ = std::fs::remove_file(&self.program.file);
    }
}

/// The worker and what it forked, which are one group.
#[cfg(unix)]
fn signal(pid: u32, hard: bool) {
    use nix::sys::signal::{Signal, killpg};
    let signal = if hard {
        Signal::SIGKILL
    } else {
        Signal::SIGTERM
    };
    let _ = killpg(nix::unistd::Pid::from_raw(pid as i32), signal);
}
#[cfg(not(unix))]
fn signal(_pid: u32, _hard: bool) {}

fn read<T: serde::de::DeserializeOwned>(payload: Value) -> Result<T, CallError> {
    serde_json::from_value(payload).map_err(|error| refused(error.to_string()))
}

impl SealTransport for NativeTransport {
    fn adapter(
        &self,
        suffix: &'static str,
        payload: Value,
        _timeout: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>> {
        Box::pin(async move {
            let status = match suffix {
                WORKER_START_SEALED => return self.start(read(payload)?),
                // What the language refuses is an error of the call, and the system gives no list
                // of what it refused: there is no event to tell.
                WORKER_SEAL_EVENTS => {
                    let request: WorkerSealEventsRequest = read(payload)?;
                    return serde_json::to_value(WorkerSealEventsResponse {
                        run: request.run,
                        events: Vec::new(),
                        next: request.after,
                        dropped: 0,
                    })
                    .map_err(|error| refused(error.to_string()));
                }
                WORKER_STATUS => self.status()?,
                WORKER_STOP => {
                    let request: WorkerStopRequest = read(payload)?;
                    self.stop(Duration::from_millis(request.grace_ms)).await?
                }
                other => return Err(refused(format!("a process has no {other}"))),
            };
            serde_json::to_value(status).map_err(|error| refused(error.to_string()))
        })
    }

    fn engine(
        &self,
        function: &'static str,
        payload: Value,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<Value, CallError>> {
        self.engine.engine(function, payload, timeout)
    }

    /// The log gets each line from the pipes of the process.
    fn follow_logs(&self, _auth: String, _vm_id: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let end = lock(&self.process)
                .as_ref()
                .map(|process| process.end.clone());
            if let Some(mut end) = end {
                let _ = end.wait_for(Option::is_some).await;
            }
        })
    }
}
