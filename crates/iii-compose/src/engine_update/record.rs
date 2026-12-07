// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `engine-update.json`: what an engine update in progress needs to survive its own restart.
//!
//! The old binary writes it before it swaps itself out; the new one reads it before it starts
//! anything, the guard watches it, and the old binary reads it again when it comes back. Every
//! read-modify-write happens under `engine-update.lock`, so the three never interleave.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{
    error::{ComposeError, Result},
    process::BirthIdentity,
};

const SCHEMA: u32 = 1;
const RECORD: &str = "engine-update.json";
const LOCK: &str = "engine-update.lock";
const BACKUP: &str = "engine-update";
const GUARD_LOG: &str = "engine-update-guard.log";
const STOP: &str = "engine-update.stop";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// The old engine is stopping, or the new one is starting.
    Restarting,
    /// The new engine runs and waits for the workers that ran before.
    Verifying,
    /// The old binary, file and lock are back; the old engine finishes the operation.
    RollingBack,
    /// The new engine runs every worker that ran before.
    Complete,
    /// Rolled back, and the old engine finished the operation.
    Failed,
}

impl Phase {
    pub fn finished(self) -> bool {
        matches!(self, Self::Complete | Self::Failed)
    }
}

/// What restarts the daemon when its process ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Supervisor {
    Systemd,
    Launchd,
    /// A shell, `nohup`: nothing starts it again but the guard.
    None,
}

impl Supervisor {
    /// The supervisor of this process, from what it put in the environment.
    pub fn detect() -> Self {
        Supervision::detect().supervisor
    }
}

/// What restarts the daemon, and how the update's guard outlives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Supervision {
    pub supervisor: Supervisor,
    pub guard: GuardLaunch,
    /// Why a daemon a service manager seems to run is not counted as supervised: it is not the
    /// manager's own process, so nothing would start it again.
    pub note: Option<String>,
}

/// How the guard is started so that the end of the daemon does not end it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardLaunch {
    /// In a session of its own: enough with no supervisor, under launchd (which signals only
    /// the job's process group), and under a systemd service with `KillMode=process`.
    Direct,
    /// In a transient systemd scope of its own: the service kills its whole control group when
    /// the daemon crashes or stops, and the scope is not part of it.
    Scope { user: bool },
    /// Nothing the guard can do survives the service: the update is refused, with why.
    Impossible(String),
}

/// A systemd service this process runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdUnit {
    pub name: String,
    /// A unit of a user's manager (`systemctl --user`), not of the system's.
    pub user: bool,
}

impl Supervision {
    pub fn detect() -> Self {
        #[cfg(debug_assertions)]
        if let Ok(kind) = std::env::var("III_TEST_ENGINE_UPDATE_SUPERVISOR") {
            // Debug builds only: a test plays the supervisor, restarting the daemon itself.
            let supervisor = match kind.as_str() {
                "systemd" => Supervisor::Systemd,
                "launchd" => Supervisor::Launchd,
                _ => Supervisor::None,
            };
            return Self {
                supervisor,
                guard: GuardLaunch::Direct,
                note: None,
            };
        }
        // systemd sets it for the processes of a service, and a service may pass it on to a
        // terminal or a shell it starts: only a process in a service's control group is in it,
        // and only the service's main process is the one systemd starts again.
        if std::env::var_os("INVOCATION_ID").is_some()
            && let Some(unit) = systemd_unit()
        {
            let can_scope = which("systemd-run").is_some() && (unit.user || is_root());
            let (kill_mode, main_pid) = match unit_properties(&unit) {
                Ok((kill_mode, main_pid)) => (Ok(kill_mode), main_pid),
                Err(why) => (Err(why), None),
            };
            let guard = guard_launch(&unit, kill_mode, can_scope);
            let (supervisor, note) = systemd_supervisor(&unit, main_pid, std::process::id());
            return Self {
                supervisor,
                guard,
                note,
            };
        }
        // launchd names the job; Terminal names its own windows `application.*`, and a shell
        // outside any of them says `0`. A process the job started passes it on, so only one
        // launchd itself started (its parent when it started) is the job's.
        if let Ok(service) = std::env::var("XPC_SERVICE_NAME")
            && !service.is_empty()
            && service != "0"
            && !service.starts_with("application.")
        {
            let (supervisor, note) = launchd_supervisor(&service, parent_at_start());
            return Self {
                supervisor,
                guard: GuardLaunch::Direct,
                note,
            };
        }
        Self {
            supervisor: Supervisor::None,
            guard: GuardLaunch::Direct,
            note: None,
        }
    }
}

/// Whether systemd starts this process again: only when it is `unit`'s main process.
pub fn systemd_supervisor(
    unit: &SystemdUnit,
    main_pid: Option<u32>,
    me: u32,
) -> (Supervisor, Option<String>) {
    const UNSUPERVISED: &str = "so the update counts on no supervisor: after a crash its guard \
                                starts the old daemon itself";
    match main_pid {
        Some(pid) if pid == me => (Supervisor::Systemd, None),
        Some(pid) if pid != 0 => (
            Supervisor::None,
            Some(format!(
                "iii runs in the systemd service {} but is not its main process (pid {pid} is), \
                 {UNSUPERVISED}.",
                unit.name
            )),
        ),
        _ => (
            Supervisor::None,
            Some(format!(
                "systemd did not say which process is the main one of {}, {UNSUPERVISED}.",
                unit.name
            )),
        ),
    }
}

/// Whether launchd starts this process again as job `service`: only when launchd (pid 1) was
/// its parent when it started.
pub fn launchd_supervisor(service: &str, parent: Option<u32>) -> (Supervisor, Option<String>) {
    match parent {
        Some(1) => (Supervisor::Launchd, None),
        parent => (
            Supervisor::None,
            Some(format!(
                "XPC_SERVICE_NAME names the launchd job {service}, but launchd did not start this \
                 process ({}), so the update counts on no supervisor: after a crash its guard \
                 starts the old daemon itself.",
                match parent {
                    Some(pid) => format!("its parent was pid {pid}"),
                    None => "its parent is not known".to_string(),
                }
            )),
        ),
    }
}

static PARENT_AT_START: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

/// Remembers this process's parent as it started: a parent that exits later hands it to pid 1,
/// which must not be taken for launchd starting it.
pub fn remember_parent() {
    #[cfg(unix)]
    let _ = PARENT_AT_START.set(nix::unistd::getppid().as_raw() as u32);
}

fn parent_at_start() -> Option<u32> {
    PARENT_AT_START.get().copied()
}

/// How the guard survives `unit`. `kill_mode` is the unit's `KillMode` as its manager answered
/// (`None` when the answer named none), or why it could not be asked; `can_scope` says whether
/// `systemd-run` can put the guard in a scope of that manager (installed, and a user unit or
/// root). A manager that cannot be asked refuses the update before anything is downloaded: a
/// guard the service may kill, or one placed through a bus that is not there, guards nothing.
pub fn guard_launch(
    unit: &SystemdUnit,
    kill_mode: std::result::Result<Option<String>, String>,
    can_scope: bool,
) -> GuardLaunch {
    let kill_mode = match kill_mode {
        Ok(kill_mode) => kill_mode,
        Err(reason) => {
            return GuardLaunch::Impossible(format!(
                "iii cannot ask systemd how it stops the engine's service {} ({reason}), so it \
                 cannot keep the update's safety guard running: start the engine from a shell, \
                 or fix systemd's bus, to update it.",
                unit.name
            ));
        }
    };
    if matches!(kill_mode.as_deref(), Some("process" | "none")) {
        return GuardLaunch::Direct;
    }
    // `control-group`, `mixed`, or none named (systemd's default is `control-group`).
    if can_scope {
        return GuardLaunch::Scope { user: unit.user };
    }
    GuardLaunch::Impossible(format!(
        "The engine's service {} stops the update's safety guard along with the engine: set \
         KillMode=process in its [Service] section, reload it, and restart it.",
        unit.name
    ))
}

/// The systemd service whose control group holds this process, from `/proc/self/cgroup`.
pub fn systemd_unit() -> Option<SystemdUnit> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
        unit_of_cgroup(&text)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The service a `/proc/<pid>/cgroup` text names, on the unified hierarchy or systemd's own.
pub fn unit_of_cgroup(text: &str) -> Option<SystemdUnit> {
    let path = text.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        let (_, controllers, path) = (fields.next()?, fields.next()?, fields.next()?);
        (controllers.is_empty() || controllers == "name=systemd").then_some(path)
    })?;
    let parts = path
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let leaf = *parts.last()?;
    if !leaf.ends_with(".service") || leaf.starts_with("user@") {
        return None;
    }
    let user = parts
        .iter()
        .any(|part| part.starts_with("user@") && part.ends_with(".service"));
    Some(SystemdUnit {
        name: leaf.to_string(),
        user,
    })
}

/// `KillMode` and `MainPID` of `unit`, as its manager says, or why it could not be asked.
type UnitProperties = (Option<String>, Option<u32>);

fn unit_properties(unit: &SystemdUnit) -> std::result::Result<UnitProperties, String> {
    let mut command = std::process::Command::new("systemctl");
    if unit.user {
        command.arg("--user");
    }
    let output = command
        .args([
            "show",
            "--property=KillMode",
            "--property=MainPID",
            "--",
            &unit.name,
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("systemctl did not run: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let kill_mode = kill_mode_of(
        output.status.success(),
        &stdout,
        &String::from_utf8_lossy(&output.stderr),
    )?;
    Ok((kill_mode, main_pid_of(&stdout)))
}

/// The `MainPID` `systemctl show` answered; `None` when it named none.
pub fn main_pid_of(stdout: &str) -> Option<u32> {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("MainPID="))
        .and_then(|pid| pid.trim().parse().ok())
}

/// What `systemctl show --property=KillMode` answered: the mode, `None` when it named none, or
/// why it failed.
pub fn kill_mode_of(
    succeeded: bool,
    stdout: &str,
    stderr: &str,
) -> std::result::Result<Option<String>, String> {
    if !succeeded {
        let said = stderr.trim();
        return Err(if said.is_empty() {
            "systemctl show failed".to_string()
        } else {
            format!("systemctl show failed: {said}")
        });
    }
    Ok(stdout
        .lines()
        .find_map(|line| line.strip_prefix("KillMode="))
        .map(|mode| mode.trim().to_string())
        .filter(|mode| !mode.is_empty()))
}

/// `program` on `PATH`, or in `/usr/bin` and `/bin` when `PATH` misses it.
pub fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain([PathBuf::from("/usr/bin"), PathBuf::from("/bin")])
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        nix::unistd::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// One worker the update moves: shown in the terminal event's results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerMove {
    pub key: String,
    pub from: Option<String>,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub schema: u32,
    pub operation_id: String,
    pub from: String,
    pub to: String,
    pub phase: Phase,
    /// The binary the daemon runs, which the update replaces.
    pub exe_path: PathBuf,
    /// The daemon's command line and directory, to start it again.
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// Where the daemon's output went, when it was a file: a daemon the guard starts writes there
    /// too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<PathBuf>,
    pub compose_file: PathBuf,
    pub lock_file: PathBuf,
    /// Whether the lock existed before the update: a rollback removes one the update created.
    pub lock_existed: bool,
    /// The state of every container before the update.
    pub before: BTreeMap<String, String>,
    /// The workers the new engine must run, each one ready before the update and able to run
    /// on the new engine.
    pub verify: Vec<String>,
    pub moves: Vec<WorkerMove>,
    /// How many times the new binary started; past [`super::MAX_ATTEMPTS`] it rolls back.
    pub attempts: u32,
    /// Unix seconds by which the new binary must have started verifying.
    pub restart_deadline: u64,
    /// Unix seconds by which verifying must have ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_deadline: Option<u64>,
    /// The daemon's process: the same across the update's own restarts, a new one when a
    /// supervisor starts it again.
    pub pid: u32,
    /// When [`Self::pid`] started, so a recycled pid is never taken for the daemon: neither
    /// counted alive nor signalled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid_birth: Option<BirthIdentity>,
    pub supervisor: Supervisor,
    /// The guard watching the update, written by the guard once it runs: the old binary swaps
    /// itself out only after it saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_pid: Option<u32>,
    /// Unix seconds by which the new engine must have its project up and be verifying. Set
    /// once it started; the verification has its own deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_deadline: Option<u64>,
    /// Unix seconds of the new daemon's last sign of life while its project starts: a slow
    /// start keeps it fresh, a hung process does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat: Option<u64>,
    /// The operator stopped the daemon during the update: after the rollback, nothing starts
    /// it again.
    #[serde(default)]
    pub no_restart: bool,
    /// Why the old binary could not be put back at [`Self::exe_path`] (a read-only directory, a
    /// full disk). The old engine then runs from the saved copy until it restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_failed: Option<String>,
    pub requested: usize,
    /// When the operation was accepted, in Unix milliseconds.
    pub accepted_at_ms: u64,
    pub last_sequence: u64,
    /// The event `last_sequence` numbers, shown by `compose::operation` across the restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event: Option<crate::operation::ProgressEvent>,
    /// Why it rolled back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Whether the `rolling-back` event went out before the restart.
    #[serde(default)]
    pub rollback_announced: bool,
    /// Unix seconds when it finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    /// How it ended, for `compose::operation` after a later restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
}

/// The terminal event of a finished update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub succeeded: bool,
    pub detail: String,
    pub results: serde_json::Value,
}

/// Where one project keeps its engine update.
#[derive(Debug, Clone)]
pub struct Paths {
    pub record: PathBuf,
    pub lock: PathBuf,
    /// `iii.old`, `iii.new`, and the compose file and its lock as they were.
    pub backup: PathBuf,
}

impl Paths {
    pub fn for_project(compose_file: &Path) -> Self {
        Self::in_dir(&crate::state::StateStore::project_dir(compose_file))
    }

    pub fn in_dir(dir: &Path) -> Self {
        Self {
            record: dir.join(RECORD),
            lock: dir.join(LOCK),
            backup: dir.join(BACKUP),
        }
    }

    pub fn old_binary(&self) -> PathBuf {
        self.backup.join("iii.old")
    }

    pub fn new_binary(&self) -> PathBuf {
        self.backup.join("iii.new")
    }

    pub fn old_compose(&self) -> PathBuf {
        self.backup.join("worker-compose.yaml")
    }

    pub fn old_lock(&self) -> PathBuf {
        self.backup.join("worker-compose.lock")
    }

    /// Beside the record, not in the backup: it stays after the update ended, to say what the
    /// guard saw.
    pub fn guard_log(&self) -> PathBuf {
        self.record.with_file_name(GUARD_LOG)
    }

    /// The operator's stop during an update ([`mark_stop`]), beside the record and apart from its
    /// lock: the lock may be held for as long as a binary takes to copy.
    pub fn stop(&self) -> PathBuf {
        self.record.with_file_name(STOP)
    }

    /// The paths of the project whose record is `record`.
    pub fn of_record(record: &Path) -> Self {
        Self::in_dir(record.parent().unwrap_or_else(|| Path::new(".")))
    }
}

/// Whether `path` is an update's saved copy of the old binary ([`Paths::old_binary`]): a daemon
/// that runs from it after a rollback that could not put it back.
pub fn is_saved_binary(path: &Path) -> bool {
    path.file_name() == Some(std::ffi::OsStr::new("iii.old"))
        && path.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new(BACKUP))
}

/// The record lock, held while it lives.
pub struct Locked {
    _lock: fslock::LockFile,
    paths: Paths,
}

impl Locked {
    /// Waits for the record lock of `paths`.
    pub fn acquire(paths: &Paths) -> Result<Self> {
        if let Some(dir) = paths.lock.parent() {
            std::fs::create_dir_all(dir).map_err(io(dir))?;
        }
        let mut lock = fslock::LockFile::open(&paths.lock).map_err(io(&paths.lock))?;
        lock.lock().map_err(io(&paths.lock))?;
        Ok(Self {
            _lock: lock,
            paths: paths.clone(),
        })
    }

    /// The record lock of `paths`, unless the project's state is gone: a guard that outlives
    /// its project must not create it again.
    pub fn existing(paths: &Paths) -> Result<Option<Self>> {
        if !paths.record.exists() {
            return Ok(None);
        }
        let mut lock = match fslock::LockFile::open(&paths.lock) {
            Ok(lock) => lock,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io(&paths.lock)(error)),
        };
        lock.lock().map_err(io(&paths.lock))?;
        Ok(Some(Self {
            _lock: lock,
            paths: paths.clone(),
        }))
    }

    /// The record lock of `paths` when nobody holds it; [`Held::Busy`] when somebody does, a
    /// daemon that hangs while it holds it included. `None` once the project's state is gone.
    pub fn try_existing(paths: &Paths) -> Result<Option<Held>> {
        if !paths.record.exists() {
            return Ok(None);
        }
        let mut lock = match fslock::LockFile::open(&paths.lock) {
            Ok(lock) => lock,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io(&paths.lock)(error)),
        };
        if !lock.try_lock().map_err(io(&paths.lock))? {
            return Ok(Some(Held::Busy));
        }
        Ok(Some(Held::Locked(Self {
            _lock: lock,
            paths: paths.clone(),
        })))
    }

    /// The record as it is on disk: missing, damaged (torn, or of another schema), or found.
    pub fn load(&self) -> Result<Loaded> {
        load_unlocked(&self.paths)
    }

    /// The record, if there is one. A damaged one is an error: an update in progress is never
    /// taken for no update.
    pub fn read(&self) -> Result<Option<Record>> {
        match self.load()? {
            Loaded::Missing => Ok(None),
            Loaded::Found(record) => Ok(Some(*record)),
            Loaded::Damaged => Err(damaged(&self.paths)),
        }
    }

    /// The record, or `fallback` when the one on disk is damaged: the last copy this process
    /// read stands in for it, and the next write replaces the damaged one.
    pub fn read_or(&self, fallback: &Record) -> Result<Option<Record>> {
        match self.load()? {
            Loaded::Missing => Ok(None),
            Loaded::Found(record) => Ok(Some(*record)),
            Loaded::Damaged => {
                crate::report::daemon_line(
                    &format!(
                        "engine update: {} is damaged; going on from the copy read before",
                        self.paths.record.display()
                    ),
                    true,
                );
                Ok(Some(fallback.clone()))
            }
        }
    }

    pub fn write(&self, record: &Record) -> Result<()> {
        let text = serde_json::to_vec_pretty(record).map_err(|error| ComposeError::Io {
            path: self.paths.record.clone(),
            source: std::io::Error::other(error),
        })?;
        write_atomically(&self.paths.record, &text)
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }
}

/// What [`Locked::load`] found.
#[derive(Debug)]
pub enum Loaded {
    Missing,
    /// Unreadable: torn by a crash mid-write on a file system that does not keep renames
    /// atomic, or written by another schema.
    Damaged,
    Found(Box<Record>),
}

pub fn damaged(paths: &Paths) -> ComposeError {
    ComposeError::EngineUpdateFailed {
        reason: format!(
            "{} is damaged, so the engine update in progress cannot be read",
            paths.record.display()
        ),
    }
}

impl Record {
    pub fn schema() -> u32 {
        SCHEMA
    }

    /// Records this process as the daemon: its pid and when it started.
    pub fn claim(&mut self) {
        self.pid = std::process::id();
        self.pid_birth = Some(crate::process::birth_identity(self.pid));
    }

    /// What one look says of the daemon the record names: it runs (alive, not a zombie, the
    /// same process that wrote it, not one that got its pid since), it is gone, or this look
    /// could not tell.
    pub fn daemon_liveness(&self) -> Liveness {
        liveness(self.pid, self.pid_birth.as_ref())
    }
}

/// What one look at a recorded daemon says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    Alive,
    /// Gone: no such process, a zombie, or another process with its pid.
    Dead,
    /// It runs, but its start time could not be read this time, so whether it is the process
    /// the record names is not known. Never taken for dead: nothing is rolled back or started
    /// on it.
    Unknown,
}

/// How long apart the two looks of [`confirmed_dead`] are.
pub const DEAD_RECHECK: Duration = Duration::from_millis(200);

/// [`Liveness`] of `pid`, as the process `birth` describes when it is known. Without a start
/// time to compare (an unsupported platform, or a record without one), a running pid counts as
/// alive: the caller then waits rather than acts. A pid the system gave to another process since
/// then counts as alive too, for as long as that process runs: the guard waits on it until its
/// lifetime ends, and never signals it ([`same_process`] needs a start time).
pub fn liveness(pid: u32, birth: Option<&BirthIdentity>) -> Liveness {
    if pid == 0 || !running(pid) {
        return Liveness::Dead;
    }
    match birth {
        Some(BirthIdentity::StartTime(recorded)) => match crate::process::birth_identity(pid) {
            BirthIdentity::StartTime(current) if current == *recorded => Liveness::Alive,
            BirthIdentity::StartTime(_) => Liveness::Dead,
            // Unreadable: gone since the first look, or its `/proc` entry not readable now.
            BirthIdentity::Unavailable if running(pid) => Liveness::Unknown,
            BirthIdentity::Unavailable => Liveness::Dead,
        },
        Some(BirthIdentity::Unavailable) | None => Liveness::Alive,
    }
}

/// Whether `pid` is gone by two looks [`DEAD_RECHECK`] apart that both say so: one look that
/// could not tell, or that saw it, is not enough.
pub fn confirmed_dead(pid: u32, birth: Option<&BirthIdentity>) -> bool {
    if liveness(pid, birth) != Liveness::Dead {
        return false;
    }
    std::thread::sleep(DEAD_RECHECK);
    liveness(pid, birth) == Liveness::Dead
}

/// Whether two files hold the same bytes, read a piece at a time.
pub fn same_content(a: &Path, b: &Path) -> bool {
    use std::io::Read;

    let (Ok(mut a), Ok(mut b)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    match (a.metadata(), b.metadata()) {
        (Ok(left), Ok(right)) if left.len() == right.len() => {}
        _ => return false,
    }
    let (mut left, mut right) = (vec![0_u8; 1 << 16], vec![0_u8; 1 << 16]);
    loop {
        let Ok(read) = a.read(&mut left) else {
            return false;
        };
        if read == 0 {
            return true;
        }
        if b.read_exact(&mut right[..read]).is_err() || left[..read] != right[..read] {
            return false;
        }
    }
}

/// Records that the operator stopped the daemon during update `operation_id`: a file of its own
/// beside the record, created only if none is there (`O_CREAT|O_EXCL`), holding the operation's
/// id. It takes no lock, which a rollback may hold for as long as a binary takes to copy, and no
/// fsync: it is there or not, and a torn write still names no other operation (see
/// [`stop_marked`]). A marker another operation left is replaced. Best effort: a stop that cannot
/// be written counts as a crash.
pub fn mark_stop(paths: &Paths, operation_id: &str) {
    use std::io::Write;

    for _ in 0..2 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(paths.stop())
        {
            Ok(mut file) => {
                let _ = file.write_all(operation_id.as_bytes());
                return;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if stop_marked(paths, operation_id) {
                    return;
                }
                let _ = std::fs::remove_file(paths.stop());
            }
            Err(_) => return,
        }
    }
}

/// Whether the operator stopped the daemon during update `operation_id` ([`mark_stop`]). An empty
/// or torn marker counts: it is there, and names no other operation.
pub fn stop_marked(paths: &Paths, operation_id: &str) -> bool {
    match std::fs::read(paths.stop()) {
        Ok(text) => {
            let text = String::from_utf8_lossy(&text);
            let text = text.trim();
            text == operation_id || operation_id.starts_with(text)
        }
        Err(_) => false,
    }
}

/// Removes the stop marker, once the update it belongs to is settled, or before a new one.
pub fn clear_stop(paths: &Paths) {
    match std::fs::remove_file(paths.stop()) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => crate::report::daemon_line(
            &format!(
                "engine update: could not remove {}: {error}",
                paths.stop().display()
            ),
            true,
        ),
    }
}

/// Whether `pid` may be signalled as the process `birth` describes: only on a verified match.
pub fn same_process(pid: u32, birth: Option<&BirthIdentity>) -> bool {
    pid != 0
        && running(pid)
        && birth.is_some_and(|recorded| recorded.matches(&crate::process::birth_identity(pid)))
}

/// Whether `pid` runs: a zombie waiting for its parent does not.
fn running(pid: u32) -> bool {
    #[cfg(unix)]
    {
        use nix::{errno::Errno, sys::signal::kill, unistd::Pid};

        match kill(Pid::from_raw(pid as i32), None) {
            Ok(()) | Err(Errno::EPERM) => {}
            Err(_) => return false,
        }
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // The state follows the command name, which is in parentheses and may hold anything.
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.trim_start().chars().next());
            return !matches!(state, Some('Z' | 'X'));
        }
        true
    }
    #[cfg(not(unix))]
    {
        crate::process::is_running(pid)
    }
}

/// The record of `paths` as it is on disk, read without its lock: every write is an atomic
/// rename, so it is the last record written whole, though it may change at once.
pub fn load_unlocked(paths: &Paths) -> Result<Loaded> {
    let text = match std::fs::read(&paths.record) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Loaded::Missing);
        }
        Err(error) => return Err(io(&paths.record)(error)),
    };
    Ok(match serde_json::from_slice::<Record>(&text) {
        Ok(record) if record.schema == SCHEMA => Loaded::Found(Box::new(record)),
        Ok(_) | Err(_) => Loaded::Damaged,
    })
}

/// What [`Locked::try_existing`] found.
pub enum Held {
    Locked(Locked),
    /// Another process holds the lock.
    Busy,
}

/// Writes `bytes` to `path` through a sibling temporary file, synced, renamed over it, and the
/// directory synced: a crash leaves the old content or the new, never half of it. A symlink is
/// written through, to its target, and an existing file keeps its permissions.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomically_with_mode(path, bytes, None)
}

/// [`write_atomically`], with `mode` for the file when given instead of the one it had.
pub fn write_atomically_with_mode(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    use std::io::Write;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    let target = through_symlinks(path);
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(io(dir))?;
    let temporary = dir.join(format!(
        ".{}.{}.{}.tmp",
        target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        mode.or_else(|| {
            std::fs::metadata(&target)
                .ok()
                .map(|metadata| metadata.permissions().mode() & 0o7777)
        })
    };
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, &target)?;
        sync_dir(dir)
    })();
    written.map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        io(&target)(error)
    })
}

/// `path`, or the file it links to when it is a symlink, however many links deep.
fn through_symlinks(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => match std::fs::read_link(&current)
            {
                Ok(link) => {
                    current = match current.parent() {
                        Some(parent) if link.is_relative() => parent.join(link),
                        _ => link,
                    };
                }
                Err(_) => break,
            },
            _ => break,
        }
    }
    current
}

/// Makes a rename in `dir` durable.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

pub fn io(path: &Path) -> impl FnOnce(std::io::Error) -> ComposeError + '_ {
    move |source| ComposeError::Io {
        path: path.to_path_buf(),
        source,
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|now| now.as_secs())
        .unwrap_or_default()
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|now| now.as_millis() as u64)
        .unwrap_or_default()
}

/// `now` plus `after`, in Unix seconds.
pub fn deadline(after: Duration) -> u64 {
    now_secs().saturating_add(after.as_secs())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn record() -> Record {
        Record {
            schema: SCHEMA,
            operation_id: "op".into(),
            from: "0.28.0".into(),
            to: "0.28.1".into(),
            phase: Phase::Restarting,
            exe_path: "/bin/iii".into(),
            argv: vec!["iii".into(), "compose".into(), "--up".into()],
            cwd: "/".into(),
            stdout: None,
            stderr: None,
            compose_file: "/p/worker-compose.yaml".into(),
            lock_file: "/p/worker-compose.lock".into(),
            lock_existed: true,
            before: BTreeMap::from([("api".into(), "ready".into())]),
            verify: vec!["api".into()],
            moves: Vec::new(),
            attempts: 0,
            restart_deadline: deadline(Duration::from_secs(90)),
            verify_deadline: None,
            pid: 1,
            pid_birth: None,
            supervisor: Supervisor::None,
            guard_pid: None,
            up_deadline: None,
            heartbeat: None,
            no_restart: false,
            restore_failed: None,
            requested: 1,
            accepted_at_ms: now_ms(),
            last_sequence: 7,
            last_event: None,
            reason: None,
            rollback_announced: false,
            finished_at: None,
            outcome: None,
        }
    }

    #[test]
    fn the_record_survives_a_round_trip_under_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(dir.path());
        let locked = Locked::acquire(&paths).unwrap();
        assert!(locked.read().unwrap().is_none());
        let written = record();
        locked.write(&written).unwrap();
        let read = locked.read().unwrap().unwrap();
        assert_eq!(read.phase, Phase::Restarting);
        assert_eq!(read.verify, vec!["api".to_string()]);
        assert_eq!(read.last_sequence, 7);
        let text = std::fs::read_to_string(&paths.record).unwrap();
        assert!(text.contains("\"phase\": \"restarting\""), "{text}");
    }

    #[test]
    fn a_torn_record_or_one_of_another_schema_is_damaged_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(dir.path());
        let locked = Locked::acquire(&paths).unwrap();
        for text in [
            r#"{"schema": 99}"#,
            r#"{"schema": 1, "operation_id": "op", "fr"#,
        ] {
            std::fs::write(&paths.record, text).unwrap();
            assert!(matches!(locked.load().unwrap(), Loaded::Damaged), "{text}");
            assert!(
                locked.read().is_err(),
                "an update is never taken for none: {text}"
            );
            let fallback = record();
            let read = locked.read_or(&fallback).unwrap().unwrap();
            assert_eq!(read.operation_id, fallback.operation_id);
        }
        std::fs::remove_file(&paths.record).unwrap();
        assert!(matches!(locked.load().unwrap(), Loaded::Missing));
    }

    #[cfg(unix)]
    #[test]
    fn an_atomic_write_goes_through_a_symlink_and_keeps_the_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.yaml");
        let link = dir.path().join("worker-compose.yaml");
        std::fs::write(&real, b"before").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink("real.yaml", &link).unwrap();

        write_atomically(&link, b"after").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link stays a link"
        );
        assert_eq!(std::fs::read(&real).unwrap(), b"after");
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        write_atomically_with_mode(&link, b"again", Some(0o640)).unwrap();
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        let left = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(left, 2, "no temporary file is left beside it");
    }

    #[test]
    fn the_service_is_read_from_the_cgroup_of_either_manager() {
        let user = unit_of_cgroup(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/iii.service\n",
        )
        .unwrap();
        assert_eq!(user.name, "iii.service");
        assert!(user.user);
        let system = unit_of_cgroup("0::/system.slice/iii-engine.service\n").unwrap();
        assert_eq!(system.name, "iii-engine.service");
        assert!(!system.user);
        let v1 = unit_of_cgroup("12:cpu:/\n1:name=systemd:/system.slice/iii.service\n").unwrap();
        assert_eq!(v1.name, "iii.service");
        // A terminal's scope, or the user manager itself, is no service of ours.
        assert_eq!(
            unit_of_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/vte-spawn-1.scope\n"
            ),
            None
        );
        assert_eq!(
            unit_of_cgroup("0::/user.slice/user-1000.slice/user@1000.service/init.scope\n"),
            None
        );
    }

    #[test]
    fn the_guard_escapes_a_service_that_would_kill_it() {
        let user = SystemdUnit {
            name: "iii.service".into(),
            user: true,
        };
        let shown = |stdout: &str| kill_mode_of(true, stdout, "");
        for (stdout, can_scope, expected) in [
            ("KillMode=process\n", false, GuardLaunch::Direct),
            ("KillMode=none\n", false, GuardLaunch::Direct),
            (
                "KillMode=control-group\n",
                true,
                GuardLaunch::Scope { user: true },
            ),
            ("KillMode=mixed\n", true, GuardLaunch::Scope { user: true }),
            // No KillMode named: systemd's default, control-group.
            ("", true, GuardLaunch::Scope { user: true }),
            ("Id=iii.service\n", true, GuardLaunch::Scope { user: true }),
        ] {
            assert_eq!(
                guard_launch(&user, shown(stdout), can_scope),
                expected,
                "{stdout:?}"
            );
        }
        // A system unit not running as root cannot have a scope of the system's manager.
        let system = SystemdUnit {
            name: "iii-engine.service".into(),
            user: false,
        };
        for stdout in ["KillMode=control-group\n", ""] {
            let launch = guard_launch(&system, shown(stdout), false);
            assert!(
                matches!(&launch, GuardLaunch::Impossible(reason)
                    if reason.contains("KillMode=process") && reason.contains("iii-engine.service")),
                "{stdout:?}: {launch:?}"
            );
        }
        assert_eq!(
            guard_launch(&system, shown("KillMode=process\n"), false),
            GuardLaunch::Direct
        );
    }

    #[test]
    fn systemd_supervises_only_its_main_process() {
        let unit = SystemdUnit {
            name: "iii.service".into(),
            user: true,
        };
        assert_eq!(main_pid_of("KillMode=process\nMainPID=4242\n"), Some(4242));
        assert_eq!(main_pid_of("KillMode=process\n"), None);
        assert_eq!(
            systemd_supervisor(&unit, Some(4242), 4242),
            (Supervisor::Systemd, None)
        );
        // A shell, tmux or nohup started from the service inherits its environment and its
        // control group, but systemd starts only the main process again.
        let (supervisor, note) = systemd_supervisor(&unit, Some(17), 4242);
        assert_eq!(supervisor, Supervisor::None);
        let note = note.unwrap();
        assert!(
            note.contains("iii.service") && note.contains("not its main process"),
            "{note}"
        );
        for unknown in [None, Some(0)] {
            let (supervisor, note) = systemd_supervisor(&unit, unknown, 4242);
            assert_eq!(supervisor, Supervisor::None);
            assert!(note.unwrap().contains("did not say"));
        }
    }

    #[test]
    fn launchd_supervises_only_a_process_it_started() {
        assert_eq!(
            launchd_supervisor("dev.iii.engine", Some(1)),
            (Supervisor::Launchd, None)
        );
        for parent in [Some(812), None] {
            let (supervisor, note) = launchd_supervisor("dev.iii.engine", parent);
            assert_eq!(supervisor, Supervisor::None);
            assert!(note.unwrap().contains("dev.iii.engine"));
        }
    }

    #[test]
    fn a_stop_is_marked_while_the_records_lock_is_held() {
        let state = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(state.path());
        Locked::acquire(&paths).unwrap().write(&record()).unwrap();
        // A rollback copying a binary holds the lock: the stop is written all the same, at once.
        let held = Locked::acquire(&paths).unwrap();
        let started = std::time::Instant::now();
        mark_stop(&paths, "op-1");
        assert!(started.elapsed() < Duration::from_millis(100));
        assert!(stop_marked(&paths, "op-1"));
        assert!(!stop_marked(&paths, "op-2"), "it names its own update only");
        drop(held);
        // Marked again: it stays.
        mark_stop(&paths, "op-1");
        assert!(stop_marked(&paths, "op-1"));
        // One another update left is replaced.
        mark_stop(&paths, "op-2");
        assert!(stop_marked(&paths, "op-2") && !stop_marked(&paths, "op-1"));
        // A torn write names no other update, so it counts.
        std::fs::write(paths.stop(), "op").unwrap();
        assert!(stop_marked(&paths, "op-3"));
        clear_stop(&paths);
        assert!(!paths.stop().exists());
        assert!(!stop_marked(&paths, "op-2"));
        clear_stop(&paths);
    }

    #[test]
    fn a_manager_that_cannot_be_asked_refuses_the_update() {
        let unit = SystemdUnit {
            name: "iii.service".into(),
            user: true,
        };
        let failed = kill_mode_of(false, "", "Failed to connect to bus: No medium found\n");
        assert_eq!(
            failed,
            Err("systemctl show failed: Failed to connect to bus: No medium found".to_string())
        );
        assert_eq!(
            kill_mode_of(false, "", "  "),
            Err("systemctl show failed".to_string())
        );
        for can_scope in [true, false] {
            let launch = guard_launch(&unit, failed.clone(), can_scope);
            assert!(
                matches!(&launch, GuardLaunch::Impossible(reason)
                    if reason.contains("No medium found") && reason.contains("iii.service")),
                "{launch:?}"
            );
        }
    }

    #[test]
    fn a_daemon_is_alive_only_as_the_process_that_wrote_the_record() {
        let me = std::process::id();
        let birth = crate::process::birth_identity(me);
        assert_eq!(liveness(me, Some(&birth)), Liveness::Alive);
        assert_eq!(
            liveness(me, None),
            Liveness::Alive,
            "unknown start: a running pid counts"
        );
        if matches!(birth, BirthIdentity::StartTime(_)) {
            let other = BirthIdentity::StartTime(1);
            assert_eq!(
                liveness(me, Some(&other)),
                Liveness::Dead,
                "a recycled pid is another process"
            );
            assert!(!same_process(me, Some(&other)));
            assert!(same_process(me, Some(&birth)));
        }
        assert!(
            !same_process(me, None),
            "never signalled without a start time"
        );
        assert_eq!(liveness(0, None), Liveness::Dead);
        assert!(!confirmed_dead(me, Some(&birth)));
        assert!(confirmed_dead(0, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_zombie_is_not_alive() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let birth = crate::process::birth_identity(pid);
        // Not reaped yet: the pid stays a zombie until `wait`.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while running(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(liveness(pid, Some(&birth)), Liveness::Dead);
        assert!(!same_process(pid, Some(&birth)));
        child.wait().unwrap();
    }
}
