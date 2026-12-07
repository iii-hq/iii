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
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::error::{ComposeError, Result};

const SCHEMA: u32 = 1;
const RECORD: &str = "engine-update.json";
const LOCK: &str = "engine-update.lock";
const BACKUP: &str = "engine-update";
const GUARD_LOG: &str = "engine-update-guard.log";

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
        if std::env::var_os("INVOCATION_ID").is_some() {
            return Self::Systemd;
        }
        // launchd names the job; Terminal names its own windows `application.*`, and a shell
        // outside any of them says `0`.
        if let Ok(service) = std::env::var("XPC_SERVICE_NAME")
            && !service.is_empty()
            && service != "0"
            && !service.starts_with("application.")
        {
            return Self::Launchd;
        }
        Self::None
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
    pub supervisor: Supervisor,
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

    /// The paths of the project whose record is `record`.
    pub fn of_record(record: &Path) -> Self {
        Self::in_dir(record.parent().unwrap_or_else(|| Path::new(".")))
    }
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

    /// The record, if there is one. One this version cannot read is left alone.
    pub fn read(&self) -> Result<Option<Record>> {
        let text = match std::fs::read(&self.paths.record) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io(&self.paths.record)(error)),
        };
        match serde_json::from_slice::<Record>(&text) {
            Ok(record) if record.schema == SCHEMA => Ok(Some(record)),
            Ok(_) | Err(_) => Ok(None),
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

impl Record {
    pub fn schema() -> u32 {
        SCHEMA
    }
}

/// Writes `bytes` to `path` through a sibling temporary file and a rename, synced first: a crash
/// leaves the old content or the new, never half of it.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(io(dir))?;
    let temporary = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    ));
    let mut file = std::fs::File::create(&temporary).map_err(io(&temporary))?;
    file.write_all(bytes).map_err(io(&temporary))?;
    file.sync_all().map_err(io(&temporary))?;
    drop(file);
    std::fs::rename(&temporary, path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        io(path)(error)
    })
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
            supervisor: Supervisor::None,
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
    fn a_record_of_another_schema_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(dir.path());
        std::fs::write(&paths.record, r#"{"schema": 99}"#).unwrap();
        let locked = Locked::acquire(&paths).unwrap();
        assert!(locked.read().unwrap().is_none());
    }
}
