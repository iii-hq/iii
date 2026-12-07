// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! After the restart: what each binary does with the record when it starts, the verification
//! that ends the update on the new engine, and the end of a rollback on the old one.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
    time::Duration,
};

use super::{
    MAX_ATTEMPTS, current_version, phase,
    record::{self, Loaded, Locked, Outcome, Paths, Phase, Record},
    restart::{self, RestartPlan},
    timeouts,
};
use crate::{
    daemon::Daemon,
    error::{ComposeError, Result},
    operation::{Operation, OperationStatus, Resumed},
    state::ChildStatus,
};

/// How long a finished update still answers `compose::operation` after a later restart.
const KEEP_FINISHED: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the new engine looks at the workers it waits for.
const VERIFY_POLL: Duration = Duration::from_millis(500);

/// An engine update this start belongs to.
#[derive(Debug, Clone)]
pub(crate) enum Resume {
    /// This is the new binary: it verifies the workers that ran before.
    Trial { paths: Paths, record: Record },
    /// This is the old binary again: it finishes the operation as rolled back.
    RolledBack { paths: Paths, record: Record },
    /// The update ended before this start: `compose::operation` still answers for it.
    Finished { record: Record },
}

/// What a start does with the record it found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    /// It ended long ago: forget it.
    Forget,
    Finished,
    /// The new binary, within its attempts and its time: verify.
    Continue,
    /// The new binary, out of attempts or time: put the old one back and start it.
    RollBack(String),
    /// The old binary. With a reason when it started before the new one was verified, without
    /// one after a rollback that is already recorded.
    RolledBack(Option<String>),
    /// Neither binary of the update.
    Abandon(String),
}

fn decide(record: &Record, me: &str, now: u64) -> Decision {
    if record.phase.finished() {
        return match record.finished_at {
            Some(at) if now.saturating_sub(at) < KEEP_FINISHED.as_secs() => Decision::Finished,
            _ => Decision::Forget,
        };
    }
    if me == record.to {
        if record.phase == Phase::RollingBack {
            // Recorded, but the old binary is not back in place yet.
            return Decision::RollBack(String::new());
        }
        if record.attempts >= MAX_ATTEMPTS {
            return Decision::RollBack(format!(
                "iii {} did not start after {MAX_ATTEMPTS} attempts",
                record.to
            ));
        }
        if record.phase == Phase::Restarting && now > record.restart_deadline {
            return Decision::RollBack(format!(
                "iii {} did not start within {}s",
                record.to,
                timeouts().restart.as_secs()
            ));
        }
        if record.phase == Phase::Verifying {
            if record
                .verify_deadline
                .is_some_and(|deadline| now > deadline)
            {
                return Decision::RollBack(format!(
                    "iii {} did not verify its workers in time",
                    record.to
                ));
            }
            if record.verify_deadline.is_none()
                && record.up_deadline.is_some_and(|deadline| now > deadline)
            {
                return Decision::RollBack(format!(
                    "iii {} did not bring the project up within {}s",
                    record.to,
                    timeouts().up.as_secs()
                ));
            }
        }
        return Decision::Continue;
    }
    if me == record.from {
        return Decision::RolledBack((record.phase != Phase::RollingBack).then(|| {
            format!(
                "iii {} started again before iii {} was verified",
                record.from, record.to
            )
        }));
    }
    Decision::Abandon(format!(
        "iii {me} started instead of iii {} or iii {}",
        record.from, record.to
    ))
}

/// Brings back to at most their length the deadlines a clock set back since they were written
/// pushed away: an hour back must not give a hung engine an hour more.
fn reanchor(record: &mut Record, now: u64) {
    let limits = timeouts();
    let cap = |deadline: &mut u64, length: Duration| {
        *deadline = (*deadline).min(now.saturating_add(length.as_secs()));
    };
    cap(&mut record.restart_deadline, limits.restart);
    if let Some(deadline) = &mut record.up_deadline {
        cap(deadline, limits.up);
    }
    if let Some(deadline) = &mut record.verify_deadline {
        cap(deadline, limits.verify);
    }
}

/// Reads the record of `file`'s project before anything starts. The new binary counts its
/// attempt here, so a crash loop under a supervisor rolls back by itself; out of attempts or
/// time, it puts the old binary back and `exec`s it, and does not return. A record that another
/// daemon, still running, holds is left alone, and this start refused.
pub(crate) fn on_startup(file: &Path, start: bool) -> Result<Option<Resume>> {
    if !start {
        return Ok(None);
    }
    // As `ComposeFile::load` names it, which is how the old daemon named it.
    let file = super::check::canonical(file);
    let paths = Paths::for_project(&file);
    if !paths.record.exists() {
        return Ok(None);
    }
    let locked = Locked::acquire(&paths)?;
    let mut record = match locked.load()? {
        Loaded::Missing => return Ok(None),
        Loaded::Damaged => {
            let exe = std::env::current_exe()
                .map(|path| super::check::canonical(&path))
                .map_err(|error| ComposeError::EngineUpdateFailed {
                    reason: format!("this process cannot tell where its iii binary is: {error}"),
                })?;
            return recover_damaged(locked, &file, &exe);
        }
        Loaded::Found(record) => *record,
    };
    if record.compose_file != file {
        return Ok(None);
    }
    let me = std::process::id();
    if !record.phase.finished() && record.pid != me && record.daemon_alive() {
        return Err(ComposeError::EngineUpdateInProgress {
            pid: record.pid,
            operation_id: record.operation_id,
        });
    }
    let now = record::now_secs();
    reanchor(&mut record, now);
    match decide(&record, &current_version(), now) {
        Decision::Forget => {
            let _ = std::fs::remove_file(&paths.record);
            Ok(None)
        }
        Decision::Finished => Ok(Some(Resume::Finished { record })),
        Decision::Continue => {
            crash_for_tests("stop-before-hook");
            record.attempts += 1;
            record.claim();
            locked.write(&record)?;
            crash_for_tests("after-hook");
            Ok(Some(Resume::Trial { paths, record }))
        }
        Decision::RollBack(reason) if !paths.old_binary().is_file() => {
            // Nothing to roll back to: this engine keeps running rather than none.
            let reason = format!(
                "could not roll back to iii {}: its saved binary is gone ({reason})",
                record.from
            );
            crate::report::daemon_line(&format!("engine update: {reason}"), true);
            abandon(&locked, &paths, record, reason, now)?;
            Ok(None)
        }
        Decision::RollBack(reason) => {
            crate::report::daemon_line(&format!("engine update: rolling back: {reason}"), true);
            restart::roll_back_locked(&locked, &mut record, &reason, false)?;
            drop(locked);
            Err(restart::exec_recorded(&paths, &record))
        }
        Decision::RolledBack(reason) => {
            if let Some(reason) = reason {
                record.reason = Some(reason);
                record.rollback_announced = false;
                record.phase = Phase::RollingBack;
                locked.write(&record)?;
            }
            // This binary is already the old one; its file and lock go back with it.
            restart::restore_project(&paths, &record)?;
            record.claim();
            locked.write(&record)?;
            Ok(Some(Resume::RolledBack { paths, record }))
        }
        Decision::Abandon(reason) => {
            crate::report::daemon_line(&format!("engine update abandoned: {reason}"), true);
            abandon(&locked, &paths, record, reason, now)?;
            Ok(None)
        }
    }
}

/// Ends an update this start cannot take up as failed, for `compose::operation`, and drops its
/// saved files.
fn abandon(
    locked: &Locked,
    paths: &Paths,
    mut record: Record,
    reason: String,
    now: u64,
) -> Result<()> {
    let detail = format!("abandoned: {reason}");
    record.phase = Phase::Failed;
    record.reason = Some(reason);
    record.finished_at = Some(now);
    record.last_sequence += 1;
    record.outcome = Some(Outcome {
        succeeded: false,
        detail,
        results: results(&record, false),
    });
    locked.write(&record)?;
    let _ = std::fs::remove_dir_all(&paths.backup);
    Ok(())
}

/// A record that cannot be read while the update's saved files are still there: the update
/// fails closed. The saved binary, file and lock go back, the record is replaced by a finished
/// one when its operation can still be named, and a start on the new binary `exec`s the old one.
fn recover_damaged(locked: Locked, file: &Path, exe: &Path) -> Result<Option<Resume>> {
    let paths = locked.paths().clone();
    let recovery = recover_files(&paths, file, exe)?;
    let Some(recovery) = recovery else {
        // No saved files: no update left to undo. Kept aside to be read.
        crate::report::daemon_line(
            &format!(
                "engine update: {} is damaged and nothing was saved; starting without it",
                paths.record.display()
            ),
            true,
        );
        let _ = std::fs::rename(&paths.record, paths.record.with_extension("json.damaged"));
        return Ok(None);
    };
    match &recovery.operation {
        Some(operation) => {
            locked.write(&settled_damaged(operation, recovery.exe_path.clone(), file))?
        }
        None => {
            let _ = std::fs::rename(&paths.record, paths.record.with_extension("json.damaged"));
        }
    }
    let _ = std::fs::remove_dir_all(&paths.backup);
    drop(locked);
    crate::report::daemon_line(
        "engine update: its record was damaged; the saved binary, file and lock are back",
        true,
    );
    if recovery.binary_changed {
        // This was the new binary: start the old one in its place, as this one was started.
        let argv = std::env::args().collect::<Vec<_>>();
        let record = Record {
            argv,
            cwd: std::env::current_dir().unwrap_or_else(|_| "/".into()),
            exe_path: recovery.exe_path,
            ..settled_damaged(
                &recovery.operation.unwrap_or_default(),
                Default::default(),
                file,
            )
        };
        return Err(ComposeError::EngineUpdateFailed {
            reason: format!(
                "could not start {}: {}",
                record.exe_path.display(),
                restart::exec(&record)
            ),
        });
    }
    Ok(None)
}

/// What [`recover_files`] put back.
#[derive(Debug)]
struct Recovery {
    exe_path: std::path::PathBuf,
    /// The running binary was not the saved one: it was replaced, and must be left.
    binary_changed: bool,
    /// What could still be read of the damaged record: its operation, versions and sequence.
    operation: Option<Salvaged>,
}

#[derive(Debug, Clone, Default)]
struct Salvaged {
    operation_id: String,
    from: String,
    to: String,
    last_sequence: u64,
}

/// Puts back what the update saved, when it saved anything: the binary over the running one
/// when they differ, the compose file, and the lock (removed when none was saved).
fn recover_files(paths: &Paths, file: &Path, exe: &Path) -> Result<Option<Recovery>> {
    let old_binary = paths.old_binary();
    if !old_binary.is_file() {
        return Ok(None);
    }
    let exe_path = exe.to_path_buf();
    let binary_changed = !same_content(&exe_path, &old_binary);
    if binary_changed {
        restart::install(&old_binary, &exe_path).map_err(record::io(&exe_path))?;
    }
    let record = Record {
        lock_existed: paths.old_lock().is_file(),
        ..settled_damaged(&Salvaged::default(), exe_path.clone(), file)
    };
    restart::restore_project(paths, &record)?;
    let operation = salvage(&paths.record);
    Ok(Some(Recovery {
        exe_path,
        binary_changed,
        operation,
    }))
}

/// Whether two files hold the same bytes, read a piece at a time.
fn same_content(a: &Path, b: &Path) -> bool {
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

/// The operation a damaged record still names, when its text holds that much.
fn salvage(path: &Path) -> Option<Salvaged> {
    let text = std::fs::read(path).ok()?;
    let value = serde_json::from_slice::<serde_json::Value>(&text).ok()?;
    let field = |key: &str| value.get(key)?.as_str().map(str::to_string);
    Some(Salvaged {
        operation_id: field("operation_id")?,
        from: field("from").unwrap_or_default(),
        to: field("to").unwrap_or_default(),
        last_sequence: value
            .get("last_sequence")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
    })
}

/// The finished record of an update whose record was damaged.
fn settled_damaged(operation: &Salvaged, exe_path: std::path::PathBuf, file: &Path) -> Record {
    let reason = "the update's record was damaged".to_string();
    let mut record = Record {
        schema: Record::schema(),
        operation_id: operation.operation_id.clone(),
        from: operation.from.clone(),
        to: operation.to.clone(),
        phase: Phase::Failed,
        exe_path,
        argv: Vec::new(),
        cwd: "/".into(),
        stdout: None,
        stderr: None,
        compose_file: file.to_path_buf(),
        lock_file: crate::lockfile::lock_path(file),
        lock_existed: false,
        before: BTreeMap::new(),
        verify: Vec::new(),
        moves: Vec::new(),
        attempts: 0,
        restart_deadline: 0,
        verify_deadline: None,
        pid: 0,
        pid_birth: None,
        supervisor: record::Supervisor::None,
        guard_pid: None,
        up_deadline: None,
        heartbeat: None,
        no_restart: true,
        requested: 0,
        accepted_at_ms: record::now_ms(),
        last_sequence: operation.last_sequence + 1,
        last_event: None,
        reason: Some(reason.clone()),
        rollback_announced: true,
        finished_at: Some(record::now_secs()),
        outcome: None,
    };
    record.outcome = Some(Outcome {
        succeeded: false,
        detail: format!("rolled back to {}: {reason}", operation.from),
        results: results(&record, false),
    });
    record
}

/// A debug build stops on purpose at `point` when the tests ask: `after-hook` exits right after
/// the attempt is counted (the crash loop a supervisor runs), `stop-before-hook` and
/// `stop-in-up` freeze the process (SIGSTOP) before the attempt is counted and while the project
/// starts (a hang). Release builds have no such switch.
fn crash_for_tests(point: &str) {
    #[cfg(debug_assertions)]
    if std::env::var("III_TEST_ENGINE_UPDATE_CRASH").as_deref() == Ok(point) {
        eprintln!("[compose] III_TEST_ENGINE_UPDATE_CRASH={point}: on purpose");
        if point == "after-hook" {
            std::process::exit(70);
        }
        #[cfg(unix)]
        let _ = nix::sys::signal::raise(nix::sys::signal::Signal::SIGSTOP);
    }
    #[cfg(not(debug_assertions))]
    let _ = point;
}

/// Takes up the operation under its own id, once the engine accepted this daemon.
pub(crate) async fn resume(daemon: &Arc<Daemon>, resume: &Resume) -> Result<Arc<Operation>> {
    match resume {
        Resume::Finished { record } => {
            let operation = daemon
                .operations
                .resume(
                    record.operation_id.clone(),
                    resumed(record, phase::RESTARTING, 1),
                )
                .await;
            let outcome = record.outcome.clone().unwrap_or_else(|| Outcome {
                succeeded: record.phase == Phase::Complete,
                detail: record.reason.clone().unwrap_or_default(),
                results: results(record, record.phase == Phase::Complete),
            });
            let status = if outcome.succeeded {
                OperationStatus::Succeeded
            } else {
                OperationStatus::Failed
            };
            operation
                .settle(status, outcome.detail, Some(outcome.results))
                .await;
            Ok(operation)
        }
        Resume::Trial { paths, record } => {
            daemon.set_engine_update_running(true);
            let operation = daemon
                .operations
                .resume(
                    record.operation_id.clone(),
                    resumed(record, phase::RESTARTING, 0),
                )
                .await;
            let detail = match record.verify.len() {
                0 => format!("iii {} is up; no worker to wait for", record.to),
                1 => format!("iii {} is up; waiting for 1 worker", record.to),
                n => format!("iii {} is up; waiting for {n} workers", record.to),
            };
            operation.emit(None, phase::VERIFYING, detail).await;
            let snapshot = operation.snapshot().await;
            let up = timeouts().up;
            restart::update_or(paths, record, |current| {
                if current.operation_id != record.operation_id {
                    return;
                }
                current.last_sequence = snapshot.last_sequence;
                current.last_event = snapshot.last_event;
                if current.phase == Phase::Restarting {
                    current.phase = Phase::Verifying;
                    // The project's up may take long; the verification sets its own deadline
                    // once it is up. Until then a heartbeat says this process still moves.
                    current.verify_deadline = None;
                    current.up_deadline = Some(record::deadline(up));
                    current.heartbeat = Some(record::now_secs());
                }
            })?;
            tokio::spawn(heartbeat(paths.clone(), record.operation_id.clone()));
            crash_for_tests("stop-in-up");
            Ok(operation)
        }
        Resume::RolledBack { paths, record } => {
            daemon.set_engine_update_running(true);
            let operation = daemon
                .operations
                .resume(
                    record.operation_id.clone(),
                    resumed(record, phase::ROLLING_BACK, 0),
                )
                .await;
            if !record.rollback_announced {
                operation
                    .emit(
                        None,
                        phase::ROLLING_BACK,
                        format!("Rolling back to iii {}: {}", record.from, reason(record)),
                    )
                    .await;
                let snapshot = operation.snapshot().await;
                restart::update_or(paths, record, |current| {
                    if current.operation_id == record.operation_id {
                        current.rollback_announced = true;
                        current.last_sequence = snapshot.last_sequence;
                        current.last_event = snapshot.last_event;
                    }
                })?;
            }
            Ok(operation)
        }
    }
}

/// Says, while the project starts on the new engine, that this process still moves, until the
/// verification takes over with its own deadline.
async fn heartbeat(paths: Paths, operation_id: String) {
    let every = timeouts().heartbeat;
    loop {
        tokio::time::sleep(every).await;
        let beating = restart::update(&paths, |current| {
            if current.operation_id == operation_id
                && current.phase == Phase::Verifying
                && current.verify_deadline.is_none()
            {
                current.heartbeat = Some(record::now_secs());
            }
        })
        .is_ok_and(|current| {
            current.operation_id == operation_id
                && current.phase == Phase::Verifying
                && current.verify_deadline.is_none()
        });
        if !beating {
            return;
        }
    }
}

/// `record`'s operation where the previous process left it. `back` steps the sequence back so
/// a terminal event settled again keeps the sequence it was sent with.
fn resumed(record: &Record, phase: &str, back: u64) -> Resumed {
    Resumed {
        phase: phase.to_string(),
        requested: record.requested,
        total: 0,
        completed: 0,
        last_sequence: record.last_sequence.saturating_sub(back),
        elapsed: Duration::from_millis(record::now_ms().saturating_sub(record.accepted_at_ms)),
        // A terminal event settled again replaces it.
        last_event: if back == 0 {
            record.last_event.clone()
        } else {
            None
        },
    }
}

fn reason(record: &Record) -> &str {
    record
        .reason
        .as_deref()
        .filter(|reason| !reason.is_empty())
        .unwrap_or("the update failed")
}

/// The terminal results: the engine's move, and each worker's when the update stayed.
fn results(record: &Record, stayed: bool) -> serde_json::Value {
    let workers = if stayed {
        record
            .moves
            .iter()
            .map(|moved| serde_json::json!({"key": moved.key, "from": moved.from, "to": moved.to}))
            .collect()
    } else {
        Vec::new()
    };
    serde_json::json!({
        "engine": {"from": record.from, "to": record.to},
        "workers": workers,
    })
}

/// Starts waiting for the workers that ran before, once the project is up on the new engine.
pub(crate) fn spawn_verification(daemon: &Arc<Daemon>, operation: Arc<Operation>, resume: &Resume) {
    let Resume::Trial { paths, record } = resume else {
        return;
    };
    let daemon = Arc::clone(daemon);
    let paths = paths.clone();
    let record = record.clone();
    tokio::spawn(async move { verify(daemon, operation, paths, record).await });
}

/// How the verification ended.
#[derive(Debug, PartialEq, Eq)]
enum Verified {
    Ready,
    Failed(String),
    /// Someone else rolled it back, the guard most likely: follow.
    RolledBack,
    /// The daemon is stopping: whoever stops it decides.
    Stopping,
}

/// How one worker the update waits for stands.
#[derive(Debug, PartialEq, Eq)]
enum Standing {
    Waiting,
    /// It connected; or it exited cleanly after it had, which is no failure.
    Done,
    Failed(String),
}

async fn verify(daemon: Arc<Daemon>, operation: Arc<Operation>, paths: Paths, record: Record) {
    let limit = timeouts().verify;
    // The verification's own deadline starts now, once the project is up.
    let deadline = tokio::time::Instant::now() + limit;
    let _ = restart::update_or(&paths, &record, |current| {
        if current.operation_id == record.operation_id && current.phase == Phase::Verifying {
            current.verify_deadline = Some(record::deadline(limit));
        }
    });
    let mut waiting = record.verify.iter().cloned().collect::<BTreeSet<_>>();
    let verified = loop {
        if daemon.stop_requested() {
            break Verified::Stopping;
        }
        if rolled_back_elsewhere(&paths, &record) {
            break Verified::RolledBack;
        }
        if let Ok(states) = states(&daemon, &record.compose_file).await {
            let mut failed = None;
            for key in waiting.clone() {
                match standing(&key, states.get(&key), &record.to) {
                    Standing::Waiting => {}
                    Standing::Done => {
                        waiting.remove(&key);
                        let (event, detail) = if states.get(&key) == Some(&ChildStatus::Ready) {
                            (phase::READY, format!("Connected to iii {}", record.to))
                        } else {
                            ("stopped", format!("Exited cleanly on iii {}", record.to))
                        };
                        operation.emit(Some(&key), event, detail).await;
                    }
                    Standing::Failed(reason) => {
                        failed = Some(reason);
                        break;
                    }
                }
            }
            if let Some(reason) = failed {
                break Verified::Failed(reason);
            }
        }
        if waiting.is_empty() {
            break Verified::Ready;
        }
        if tokio::time::Instant::now() >= deadline {
            let names = waiting.iter().cloned().collect::<Vec<_>>().join(", ");
            break Verified::Failed(format!(
                "{names} did not connect to iii {} within {}s",
                record.to,
                limit.as_secs()
            ));
        }
        tokio::time::sleep(VERIFY_POLL).await;
    };
    match verified {
        Verified::Ready => complete(&daemon, &operation, &paths, &record).await,
        Verified::Failed(reason) => fail(&daemon, &operation, &paths, &record, &reason).await,
        Verified::RolledBack => {
            let reason = Locked::acquire(&paths)
                .and_then(|locked| locked.read())
                .ok()
                .flatten()
                .map(|current| reason(&current).to_string())
                .unwrap_or_else(|| "the update failed".to_string());
            fail(&daemon, &operation, &paths, &record, &reason).await;
        }
        Verified::Stopping => {}
    }
}

/// Where one worker the update waits for stands, from its state. A worker fails only when it
/// failed (a non-zero exit, out of restarts) or left the project; one that exited cleanly did
/// so after its start, which the project's up waited for, and is done.
fn standing(key: &str, state: Option<&ChildStatus>, target: &str) -> Standing {
    match state {
        None => Standing::Failed(format!("{key} is no longer in the project")),
        Some(ChildStatus::Failed) => Standing::Failed(format!("{key} failed on iii {target}")),
        Some(ChildStatus::Ready | ChildStatus::Stopped) => Standing::Done,
        Some(ChildStatus::Starting | ChildStatus::Restarting) => Standing::Waiting,
    }
}

fn rolled_back_elsewhere(paths: &Paths, record: &Record) -> bool {
    Locked::acquire(paths)
        .and_then(|locked| locked.read_or(record))
        .ok()
        .flatten()
        .is_some_and(|current| {
            current.operation_id == record.operation_id && current.phase == Phase::RollingBack
        })
}

async fn states(daemon: &Daemon, file: &Path) -> Result<BTreeMap<String, ChildStatus>> {
    let project = daemon.project(file).await?;
    Ok(project
        .status()
        .await?
        .into_iter()
        .map(|status| (status.container, status.state))
        .collect())
}

/// Every worker connected: the update stays.
async fn complete(daemon: &Daemon, operation: &Operation, paths: &Paths, record: &Record) {
    let detail = format!("updated iii {} to {}", record.from, record.to);
    let results = results(record, true);
    let sequence = operation.snapshot().await.last_sequence + 1;
    // The record says it first: from here neither a restart nor the guard rolls it back. A
    // record that cannot be read cannot say it: the update then rolls back.
    let written = Locked::acquire(paths).and_then(|locked| {
        let Some(mut current) = locked.read()? else {
            return Ok(false);
        };
        if current.operation_id != record.operation_id || current.phase != Phase::Verifying {
            return Ok(false);
        }
        current.phase = Phase::Complete;
        current.finished_at = Some(record::now_secs());
        current.last_sequence = sequence;
        current.outcome = Some(Outcome {
            succeeded: true,
            detail: detail.clone(),
            results: results.clone(),
        });
        locked.write(&current)?;
        Ok(true)
    });
    match written {
        Ok(true) => {
            operation
                .finish_with_results(OperationStatus::Succeeded, detail, Some(results))
                .await;
            let _ = std::fs::remove_dir_all(&paths.backup);
            daemon.set_engine_update_running(false);
            crate::report::daemon_line(&format!("engine updated to iii {}", record.to), false);
        }
        // Rolled back meanwhile: follow it.
        Ok(false) => {
            let reason = "the update was rolled back while the workers connected";
            fail(daemon, operation, paths, record, reason).await;
        }
        Err(error) => {
            let reason = format!("could not record the update: {error}");
            fail(daemon, operation, paths, record, &reason).await;
        }
    }
}

/// A worker that ran before does not run on the new engine: the old binary, file and lock go
/// back, and the old binary starts. The record says so before any file moves, so a crash in
/// the middle leaves a rollback to finish, never a half one taken for a trial.
async fn fail(
    daemon: &Daemon,
    operation: &Operation,
    paths: &Paths,
    record: &Record,
    reason: &str,
) {
    crate::report::daemon_line(&format!("engine update: rolling back: {reason}"), true);
    operation
        .emit(
            None,
            phase::ROLLING_BACK,
            format!("Rolling back to iii {}: {reason}", record.from),
        )
        .await;
    let snapshot = operation.snapshot().await;
    let rolled = Locked::acquire(paths).and_then(|locked| {
        let mut current = locked.read_or(record)?.unwrap_or_else(|| record.clone());
        current.rollback_announced = true;
        current.last_sequence = snapshot.last_sequence;
        current.last_event = snapshot.last_event.clone();
        let rolled = restart::roll_back_locked(&locked, &mut current, reason, true);
        if let Err(error) = &rolled {
            // The old binary could not go back: this engine keeps running rather than none,
            // and the record says the update ended, so nothing rolls it back later.
            let detail = format!("could not roll back to iii {}: {error}", record.from);
            current.phase = Phase::Failed;
            current.finished_at = Some(record::now_secs());
            current.last_sequence = snapshot.last_sequence + 1;
            current.outcome = Some(Outcome {
                succeeded: false,
                detail,
                results: results(&current, true),
            });
            let _ = locked.write(&current);
        }
        rolled.map(|()| current)
    });
    match rolled {
        Ok(current) => {
            restart::request(RestartPlan::Rollback {
                paths: paths.clone(),
                record: Box::new(current),
            });
            daemon.request_restart().await;
        }
        Err(error) => {
            let detail = format!("could not roll back to iii {}: {error}", record.from);
            crate::report::daemon_line(&format!("engine update: {detail}"), true);
            operation.finish(OperationStatus::Failed, detail).await;
            daemon.set_engine_update_running(false);
        }
    }
}

/// The old engine is back and its project is up: the operation ends as rolled back.
pub(crate) async fn finish_rolled_back(daemon: &Daemon, operation: &Operation, resume: &Resume) {
    let Resume::RolledBack { paths, record } = resume else {
        return;
    };
    let sequence = operation.snapshot().await.last_sequence + 1;
    match settle(paths, record, sequence) {
        Ok(Some(outcome)) => {
            operation
                .finish_with_results(
                    OperationStatus::Failed,
                    outcome.detail,
                    Some(outcome.results),
                )
                .await;
        }
        Ok(None) => {}
        Err(error) => {
            crate::report::daemon_line(&format!("engine update: {error}"), true);
            operation
                .finish(
                    OperationStatus::Failed,
                    format!("rolled back to iii {}: {}", record.from, reason(record)),
                )
                .await;
        }
    }
    daemon.set_engine_update_running(false);
}

/// Records a rollback as finished when the daemon stops before it could say so: a later start
/// answers for it.
pub(crate) fn settle_rolled_back(paths: &Paths, record: &Record) -> Result<()> {
    let sequence = Locked::acquire(paths)?
        .read_or(record)?
        .map(|current| current.last_sequence + 1)
        .unwrap_or_default();
    settle(paths, record, sequence).map(|_| ())
}

/// Ends a rollback in the record, once: the outcome, when it was still rolling back.
fn settle(paths: &Paths, fallback: &Record, sequence: u64) -> Result<Option<Outcome>> {
    let locked = Locked::acquire(paths)?;
    let Some(mut record) = locked.read_or(fallback)? else {
        return Ok(None);
    };
    if record.operation_id != fallback.operation_id || record.phase != Phase::RollingBack {
        return Ok(None);
    }
    let outcome = Outcome {
        succeeded: false,
        detail: format!("rolled back to {}: {}", record.from, reason(&record)),
        results: results(&record, false),
    };
    record.phase = Phase::Failed;
    record.finished_at = Some(record::now_secs());
    record.last_sequence = sequence;
    record.outcome = Some(outcome.clone());
    locked.write(&record)?;
    drop(locked);
    let _ = std::fs::remove_dir_all(&paths.backup);
    Ok(Some(outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_update::record::tests::record;

    const NOW: u64 = 1_000_000;

    fn at(phase: Phase) -> Record {
        let mut record = record();
        record.phase = phase;
        record.restart_deadline = NOW + 60;
        record
    }

    #[test]
    fn the_new_binary_verifies_within_its_attempts_and_its_time() {
        let mut fresh = at(Phase::Restarting);
        assert_eq!(decide(&fresh, "0.28.1", NOW), Decision::Continue);
        fresh.attempts = MAX_ATTEMPTS - 1;
        assert_eq!(decide(&fresh, "0.28.1", NOW), Decision::Continue);
        // A supervisor that starts it again while it verifies gets the same answer.
        let mut verifying = at(Phase::Verifying);
        verifying.verify_deadline = Some(NOW + 10);
        assert_eq!(decide(&verifying, "0.28.1", NOW), Decision::Continue);
    }

    #[test]
    fn a_crash_loop_or_a_late_start_rolls_back() {
        let mut looping = at(Phase::Restarting);
        looping.attempts = MAX_ATTEMPTS;
        assert!(matches!(
            decide(&looping, "0.28.1", NOW),
            Decision::RollBack(reason) if reason.contains("after 3 attempts")
        ));
        let late = at(Phase::Restarting);
        assert!(matches!(
            decide(&late, "0.28.1", NOW + 61),
            Decision::RollBack(reason) if reason.contains("did not start within 90s")
        ));
        let mut slow = at(Phase::Verifying);
        slow.verify_deadline = Some(NOW);
        assert!(matches!(
            decide(&slow, "0.28.1", NOW + 1),
            Decision::RollBack(reason) if reason.contains("in time")
        ));
        // Recorded as rolled back, but the new binary is still in place.
        assert!(matches!(
            decide(&at(Phase::RollingBack), "0.28.1", NOW),
            Decision::RollBack(_)
        ));
    }

    #[test]
    fn the_old_binary_finishes_the_rollback() {
        assert_eq!(
            decide(&at(Phase::RollingBack), "0.28.0", NOW),
            Decision::RolledBack(None)
        );
        assert!(matches!(
            decide(&at(Phase::Restarting), "0.28.0", NOW),
            Decision::RolledBack(Some(reason)) if reason.contains("started again")
        ));
        assert!(matches!(
            decide(&at(Phase::Verifying), "0.27.9", NOW),
            Decision::Abandon(_)
        ));
    }

    #[test]
    fn a_finished_update_answers_for_a_day() {
        let mut done = at(Phase::Complete);
        done.finished_at = Some(NOW);
        assert_eq!(decide(&done, "0.28.1", NOW + 60), Decision::Finished);
        assert_eq!(
            decide(&done, "0.28.1", NOW + KEEP_FINISHED.as_secs()),
            Decision::Forget
        );
        let mut failed = at(Phase::Failed);
        failed.finished_at = Some(NOW);
        assert_eq!(decide(&failed, "0.28.0", NOW), Decision::Finished);
    }

    #[test]
    fn a_worker_fails_only_by_failing_or_leaving_and_a_clean_exit_is_no_failure() {
        let target = "0.28.1";
        assert_eq!(
            standing("api", Some(&ChildStatus::Starting), target),
            Standing::Waiting
        );
        assert_eq!(
            standing("api", Some(&ChildStatus::Restarting), target),
            Standing::Waiting
        );
        assert_eq!(
            standing("api", Some(&ChildStatus::Ready), target),
            Standing::Done
        );
        assert_eq!(
            standing("api", Some(&ChildStatus::Stopped), target),
            Standing::Done,
            "an exit 0 after its start is not a failure"
        );
        assert_eq!(
            standing("api", Some(&ChildStatus::Failed), target),
            Standing::Failed("api failed on iii 0.28.1".into())
        );
        assert_eq!(
            standing("api", None, target),
            Standing::Failed("api is no longer in the project".into())
        );
    }

    #[test]
    fn a_project_slow_to_come_up_is_not_rolled_back_before_its_own_deadline() {
        let mut starting = at(Phase::Verifying);
        starting.verify_deadline = None;
        starting.up_deadline = Some(NOW + 600);
        assert_eq!(decide(&starting, "0.28.1", NOW + 300), Decision::Continue);
        assert!(matches!(
            decide(&starting, "0.28.1", NOW + 601),
            Decision::RollBack(reason) if reason.contains("did not bring the project up")
        ));
    }

    #[test]
    fn a_clock_set_back_does_not_push_a_deadline_away() {
        let mut record = at(Phase::Restarting);
        // Written an hour ahead of what the clock says now.
        record.restart_deadline = NOW + 3600;
        record.up_deadline = Some(NOW + 7200);
        record.verify_deadline = Some(NOW + 7200);
        reanchor(&mut record, NOW);
        let limits = timeouts();
        assert_eq!(record.restart_deadline, NOW + limits.restart.as_secs());
        assert_eq!(record.up_deadline, Some(NOW + limits.up.as_secs()));
        assert_eq!(record.verify_deadline, Some(NOW + limits.verify.as_secs()));
        // A deadline already near stays where it was.
        record.restart_deadline = NOW + 5;
        reanchor(&mut record, NOW);
        assert_eq!(record.restart_deadline, NOW + 5);
    }

    #[test]
    fn a_start_while_another_daemon_runs_the_update_is_refused_and_changes_nothing() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("worker-compose.yaml");
        std::fs::write(&file, "containers: {}\n").unwrap();
        let file = file.canonicalize().unwrap();
        let paths = Paths::for_project(&file);
        // This test process stands in for the daemon that runs the new engine.
        let mut live = at(Phase::Verifying);
        live.compose_file = file.clone();
        live.from = "0.0.1".into();
        live.to = current_version();
        live.pid = std::process::id();
        live.pid_birth = Some(crate::process::birth_identity(live.pid));
        Locked::acquire(&paths).unwrap().write(&live).unwrap();
        let before = std::fs::read(&paths.record).unwrap();

        // `on_startup` sees its own pid as the one in the record: call it as another process
        // would, with the record naming a live process that is not this one.
        let mut other = live.clone();
        let mut sleeper = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        other.pid = sleeper.id();
        other.pid_birth = Some(crate::process::birth_identity(other.pid));
        Locked::acquire(&paths).unwrap().write(&other).unwrap();
        let before_other = std::fs::read(&paths.record).unwrap();
        let refused = on_startup(&file, true).unwrap_err();
        assert_eq!(refused.code(), "ENGINE_UPDATE_RUNNING", "{refused}");
        assert_eq!(
            std::fs::read(&paths.record).unwrap(),
            before_other,
            "untouched"
        );

        // Once that process is gone, the record is this start's to take up.
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        let resumed = on_startup(&file, true).unwrap();
        assert!(matches!(resumed, Some(Resume::Trial { .. })), "{resumed:?}");
        let _ = before;
        let _ = std::fs::remove_dir_all(project.path().join(".iii"));
    }

    #[test]
    fn a_damaged_record_puts_the_saved_files_back_and_ends_the_update() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("worker-compose.yaml");
        std::fs::write(&file, "new compose\n").unwrap();
        let file = file.canonicalize().unwrap();
        let lock = crate::lockfile::lock_path(&file);
        std::fs::write(&lock, "new lock\n").unwrap();
        let paths = Paths::for_project(&file);
        std::fs::create_dir_all(&paths.backup).unwrap();
        // The saved binary is the one running, so nothing is swapped.
        let me = project.path().join("iii");
        std::fs::write(&me, b"old binary").unwrap();
        std::fs::copy(&me, paths.old_binary()).unwrap();
        std::fs::write(paths.old_compose(), "old compose\n").unwrap();
        std::fs::write(paths.old_lock(), "old lock\n").unwrap();
        // Torn mid-write.
        std::fs::write(
            &paths.record,
            br#"{"schema": 1, "operation_id": "op-9", "from": "0.28.0", "to": "0.28.1", "last_sequence": 4, "pha"#,
        )
        .unwrap();
        // A torn record does not even parse as JSON: nothing can be salvaged from it.
        let locked = Locked::acquire(&paths).unwrap();
        let resumed = recover_damaged(locked, &file, &me).unwrap();
        assert!(resumed.is_none());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old compose\n");
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "old lock\n");
        assert!(
            !paths.backup.exists(),
            "the saved files go once they are back"
        );
        assert!(!paths.record.exists(), "kept aside, not read again");
        assert!(paths.record.with_extension("json.damaged").exists());

        // One of another schema still names its operation: it ends as rolled back.
        std::fs::create_dir_all(&paths.backup).unwrap();
        std::fs::copy(&me, paths.old_binary()).unwrap();
        std::fs::write(paths.old_compose(), "old compose\n").unwrap();
        std::fs::write(&file, "new compose again\n").unwrap();
        std::fs::write(
            &paths.record,
            br#"{"schema": 99, "operation_id": "op-9", "from": "0.28.0", "to": "0.28.1", "last_sequence": 4}"#,
        )
        .unwrap();
        let locked = Locked::acquire(&paths).unwrap();
        assert!(recover_damaged(locked, &file, &me).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old compose\n");
        assert!(!lock.exists(), "no lock was saved: the update made it");
        let settled = Locked::acquire(&paths).unwrap().read().unwrap().unwrap();
        assert_eq!(settled.operation_id, "op-9");
        assert_eq!(settled.phase, Phase::Failed);
        assert_eq!(settled.last_sequence, 5);
        assert_eq!(
            settled.outcome.unwrap().detail,
            "rolled back to 0.28.0: the update's record was damaged"
        );
        assert_eq!(settled.compose_file, file);

        // On the new binary, the saved one goes back over it.
        std::fs::create_dir_all(&paths.backup).unwrap();
        std::fs::write(paths.old_binary(), b"old binary").unwrap();
        std::fs::write(&me, b"new binary").unwrap();
        std::fs::write(paths.old_compose(), "old compose\n").unwrap();
        let recovery = recover_files(&paths, &file, &me).unwrap().unwrap();
        assert!(recovery.binary_changed);
        assert_eq!(std::fs::read(&me).unwrap(), b"old binary");
    }

    #[test]
    fn a_rollback_ends_once_with_the_engine_and_no_worker_moved() {
        let state = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(state.path());
        let mut written = at(Phase::RollingBack);
        written.reason = Some("api failed on iii 0.28.1".into());
        written.moves = vec![record::WorkerMove {
            key: "api".into(),
            from: Some("1.0.0".into()),
            to: "1.1.0".into(),
        }];
        Locked::acquire(&paths).unwrap().write(&written).unwrap();

        let outcome = settle(&paths, &written, 9).unwrap().unwrap();
        assert_eq!(
            outcome.detail,
            "rolled back to 0.28.0: api failed on iii 0.28.1"
        );
        assert_eq!(
            outcome.results,
            serde_json::json!({"engine": {"from": "0.28.0", "to": "0.28.1"}, "workers": []})
        );
        let read = Locked::acquire(&paths).unwrap().read().unwrap().unwrap();
        assert_eq!(read.phase, Phase::Failed);
        assert_eq!(read.last_sequence, 9);
        assert!(settle(&paths, &written, 10).unwrap().is_none(), "only once");

        let mut stayed = written.clone();
        stayed.phase = Phase::Complete;
        assert_eq!(
            results(&stayed, true)["workers"],
            serde_json::json!([{"key": "api", "from": "1.0.0", "to": "1.1.0"}])
        );
    }
}
