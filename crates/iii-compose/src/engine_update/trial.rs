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
    /// The operator stopped the daemon as it restarted onto the new binary: the update is
    /// rolled back and ended, and this start serves nothing.
    Stopped,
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

/// The deadlines it compares are Unix seconds another process wrote, so they are wall-clock: a
/// clock set forward makes them pass early, and the update rolls back (fail-closed); one set back
/// cannot push them away, see [`reanchor`]. The guard keeps its own on a monotonic clock.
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
///
/// Two rules come first, whatever binary this is. An update the operator stopped is never taken
/// up: the old binary, file and lock go back, the update ends as rolled back, and this start
/// serves nothing ([`Resume::Stopped`], exit 0, which `Restart=on-failure` leaves stopped). And
/// the new binary never serves at the daemon's path after a rollback that could not put the old
/// one back there: it tries again, then `exec`s the old one.
///
/// `stop_requested` says whether this process was asked to stop since its handlers were
/// installed, before the update was watched (a stop after that is marked beside the record).
pub(crate) fn on_startup(
    file: &Path,
    start: bool,
    stop_requested: impl Fn() -> bool,
) -> Result<Option<Resume>> {
    if !start {
        return Ok(None);
    }
    // As `ComposeFile::load` names it, which is how the old daemon named it.
    let file = crate::spawn::canonical_compose_file(file);
    let paths = Paths::for_project(&file);
    if !paths.record.exists() {
        return Ok(None);
    }
    let locked = Locked::acquire(&paths)?;
    let mut record = match locked.load()? {
        Loaded::Missing => return Ok(None),
        Loaded::Damaged => {
            let exe = std::env::current_exe()
                .map(|path| crate::spawn::canonical_compose_file(&path))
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
    // Taken up only from a daemon two looks saw gone: a look that could not tell refuses.
    if !record.phase.finished()
        && record.pid != me
        && !record::confirmed_dead(record.pid, record.pid_birth.as_ref())
    {
        return Err(ComposeError::EngineUpdateInProgress {
            pid: record.pid,
            operation_id: record.operation_id,
        });
    }
    let now = record::now_secs();
    reanchor(&mut record, now);
    let version = current_version();
    if record.phase.finished() {
        if record.restore_failed.is_some() && version == record.to && paths.old_binary().is_file() {
            return Err(put_back_and_exec(locked, &paths, record));
        }
        return Ok(match decide(&record, &version, now) {
            // The saved binary is the only old one left: the record that says so stays.
            Decision::Forget if restore_pending(&paths, &record) => {
                Some(Resume::Finished { record })
            }
            Decision::Forget => {
                let _ = std::fs::remove_file(&paths.record);
                record::clear_stop(&paths);
                if record.restore_failed.is_some() {
                    let _ = std::fs::remove_dir_all(&paths.backup);
                }
                None
            }
            _ => Some(Resume::Finished { record }),
        });
    }
    // From here a stop of this process is marked for this update, and ends it.
    restart::watch(&paths, &record.operation_id);
    if stop_recorded(&paths, &record) || stop_requested() {
        return end_stopped(locked, &paths, record, &version, now);
    }
    match decide(&record, &version, now) {
        Decision::Forget | Decision::Finished => {
            restart::unwatch();
            Ok(None)
        }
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
            restart::unwatch();
            Ok(None)
        }
        Decision::RollBack(reason) => {
            crate::report::daemon_line(&format!("engine update: rolling back: {reason}"), true);
            restart::roll_back_locked(&locked, &mut record, &reason, false)?;
            // Stopped while the old binary went back: it is not started.
            if stop_recorded(&paths, &record) || stop_requested() {
                return end_stopped(locked, &paths, record, &version, now);
            }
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
            // Stopped while they went back: the stop stands, and nothing is served.
            if stop_recorded(&paths, &record) || stop_requested() {
                return end_stopped(locked, &paths, record, &version, now);
            }
            record.claim();
            locked.write(&record)?;
            Ok(Some(Resume::RolledBack { paths, record }))
        }
        Decision::Abandon(reason) => {
            crate::report::daemon_line(&format!("engine update abandoned: {reason}"), true);
            abandon(&locked, &paths, record, reason, now)?;
            restart::unwatch();
            Ok(None)
        }
    }
}

/// Whether the operator stopped the daemon during `record`'s update: recorded in it, or marked
/// beside it.
fn stop_recorded(paths: &Paths, record: &Record) -> bool {
    record.no_restart || record::stop_marked(paths, &record.operation_id)
}

/// The operator stopped the daemon during the update, and this start is the first to find out:
/// by a supervisor that starts it again (`kill -INT` twice ends it with 130, which
/// `Restart=on-failure` restarts), by hand, or in the instant of its own `exec`. The old binary,
/// file and lock go back, the update ends as rolled back, and nothing is served: the stop stands.
/// This answers [`Resume::Stopped`], which ends the start with exit 0.
fn end_stopped(
    locked: Locked,
    paths: &Paths,
    mut record: Record,
    version: &str,
    now: u64,
) -> Result<Option<Resume>> {
    let reason = restart::stop_reason(&record);
    record.no_restart = true;
    if !paths.old_binary().is_file() && version != record.from {
        // Nothing to roll back to, and this is not the old binary: the update ends, and this
        // binary does not run either.
        let why = format!(
            "could not roll back to iii {}: its saved binary is gone ({reason})",
            record.from
        );
        crate::report::daemon_line(&format!("engine update: {why}; nothing started"), true);
        abandon(&locked, paths, record, why, now)?;
        restart::unwatch();
        return Ok(Some(Resume::Stopped));
    }
    if paths.old_binary().is_file() {
        restart::roll_back_locked(&locked, &mut record, reason, false)?;
    } else {
        // The old binary itself, its saved copy gone: the file and the lock still go back.
        if record.phase != Phase::RollingBack {
            record.reason = Some(reason.to_string());
            record.phase = Phase::RollingBack;
        }
        locked.write(&record)?;
        restart::restore_project(paths, &record)?;
    }
    let sequence = record.last_sequence + 1;
    let settled = settle_locked(&locked, &record, sequence)?;
    drop(locked);
    if let Some((_, settled)) = &settled {
        drop_backup(paths, settled);
    }
    restart::unwatch();
    crate::report::daemon_line(
        &format!(
            "engine update: rolled back to iii {}: {}. The engine was stopped, so nothing \
             started; start it again to serve.",
            record.from,
            self::reason(&record)
        ),
        true,
    );
    Ok(Some(Resume::Stopped))
}

/// Whether the saved old binary is the only good one left: it could not be put back, and the
/// daemon's path still holds another.
fn restore_pending(paths: &Paths, record: &Record) -> bool {
    record.restore_failed.is_some()
        && paths.old_binary().is_file()
        && !record::same_content(&record.exe_path, &paths.old_binary())
}

/// This is the new binary at the daemon's path, after a rollback that could not put the old one
/// back there: it tries again, then `exec`s the old binary, from that path or from its saved
/// copy, as this one was started. Returns only the error of that `exec`.
fn put_back_and_exec(locked: Locked, paths: &Paths, mut record: Record) -> ComposeError {
    let binary = put_back(&locked, paths, &mut record);
    drop(locked);
    crate::report::daemon_line(
        &format!(
            "engine update: iii {} was rolled back, so iii {} starts instead, from {}",
            record.to,
            record.from,
            binary.display()
        ),
        true,
    );
    let target = Record {
        argv: std::env::args().collect(),
        cwd: std::env::current_dir().unwrap_or_else(|_| "/".into()),
        exe_path: binary,
        ..record
    };
    ComposeError::EngineUpdateFailed {
        reason: format!(
            "could not start {}: {}",
            target.exe_path.display(),
            restart::exec(&target)
        ),
    }
}

/// Tries again to put the saved old binary back at the daemon's path. Answers the binary to
/// start: that path once it holds the old bytes (the saved files are then dropped), else the
/// saved copy. The record says which.
fn put_back(locked: &Locked, paths: &Paths, record: &mut Record) -> std::path::PathBuf {
    let old = paths.old_binary();
    let installed = if record::same_content(&old, &record.exe_path) {
        Ok(())
    } else {
        restart::install(&old, &record.exe_path)
    };
    match installed {
        Ok(()) => {
            record.restore_failed = None;
            if let Err(error) = locked.write(record) {
                crate::report::daemon_line(&format!("engine update: {error}"), true);
            }
            let _ = std::fs::remove_dir_all(&paths.backup);
            record.exe_path.clone()
        }
        Err(error) => {
            record.restore_failed = Some(restart::unrestored(record, &old, &error));
            if let Err(error) = locked.write(record) {
                crate::report::daemon_line(&format!("engine update: {error}"), true);
            }
            old
        }
    }
}

/// Ends an update this start cannot take up as failed, for `compose::operation`, and drops its
/// saved files, unless the old binary is not back at the daemon's path: a rollback that could
/// not put it back, one a dead guard never got to, or another binary put there meanwhile. The
/// saved copy is then the only one of it, so it stays, with the record that says so
/// (`restore_failed`, as [`drop_backup`] and `restore_pending` read it).
fn abandon(
    locked: &Locked,
    paths: &Paths,
    mut record: Record,
    reason: String,
    now: u64,
) -> Result<()> {
    let old = paths.old_binary();
    if record.restore_failed.is_none()
        && old.is_file()
        && !record::same_content(&old, &record.exe_path)
    {
        record.restore_failed = Some(format!(
            "iii {} was not back at {} when iii {} started there, so its saved copy {} is kept \
             until it is",
            record.from,
            record.exe_path.display(),
            current_version(),
            old.display()
        ));
    }
    let mut detail = format!("abandoned: {reason}");
    if let Some(why) = &record.restore_failed {
        detail = format!("{detail}; {why}");
    }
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
    record::clear_stop(paths);
    drop_backup(paths, &record);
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
    let settled = |operation: &Salvaged| Record {
        restore_failed: recovery.restore_failed.clone(),
        ..settled_damaged(operation, recovery.exe_path.clone(), file)
    };
    match &recovery.operation {
        Some(operation) => {
            let mut record = settled(operation);
            if let (Some(outcome), Some(why)) = (&mut record.outcome, &recovery.restore_failed) {
                outcome.detail = format!("{}; {why}", outcome.detail);
            }
            locked.write(&record)?
        }
        None => {
            let _ = std::fs::rename(&paths.record, paths.record.with_extension("json.damaged"));
        }
    }
    record::clear_stop(&paths);
    // The saved binary is what runs next when it could not be put back: it stays.
    if recovery.restore_failed.is_none() {
        let _ = std::fs::remove_dir_all(&paths.backup);
    }
    drop(locked);
    crate::report::daemon_line(
        &match &recovery.restore_failed {
            None => {
                "engine update: its record was damaged; the saved binary, file and lock are back"
                    .to_string()
            }
            Some(why) => format!(
                "engine update: its record was damaged; the saved file and lock are back, and {why}"
            ),
        },
        true,
    );
    if recovery.binary_changed {
        // This was the new binary: start the old one in its place, as this one was started,
        // from its saved copy when it could not be put back.
        let argv = std::env::args().collect::<Vec<_>>();
        let exe_path = if recovery.restore_failed.is_some() {
            paths.old_binary()
        } else {
            recovery.exe_path
        };
        let record = Record {
            argv,
            cwd: std::env::current_dir().unwrap_or_else(|_| "/".into()),
            exe_path,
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
    /// Why the saved binary could not be put back over it: it then runs from its saved copy.
    restore_failed: Option<String>,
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
    let binary_changed = !record::same_content(&exe_path, &old_binary);
    // A binary that cannot be put back (a read-only directory, a full disk) must not fail every
    // start the same way: the old one runs from its saved copy instead.
    let restore_failed = binary_changed
        .then(|| restart::install(&old_binary, &exe_path).err())
        .flatten()
        .map(|error| {
            format!(
                "iii could not put its binary back at {} ({error}), so the old one runs from its \
                 saved copy {} until it restarts; the next start runs the binary at that path",
                exe_path.display(),
                old_binary.display()
            )
        });
    let record = Record {
        lock_existed: paths.old_lock().is_file(),
        ..settled_damaged(&Salvaged::default(), exe_path.clone(), file)
    };
    restart::restore_project(paths, &record)?;
    let operation = salvage(&paths.record);
    Ok(Some(Recovery {
        exe_path,
        binary_changed,
        restore_failed,
        operation,
    }))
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
        excluded: Vec::new(),
        verified: Vec::new(),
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
        restore_failed: None,
        requested: 0,
        accepted_at_ms: record::now_ms(),
        last_sequence: operation.last_sequence + 1,
        last_event: None,
        events: Vec::new(),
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
        Resume::Stopped => Err(ComposeError::EngineUpdateFailed {
            reason: "the engine was stopped during its update".to_string(),
        }),
        Resume::Trial { paths, record } => {
            daemon.set_engine_update_running(true);
            let operation = daemon
                .operations
                .resume(
                    record.operation_id.clone(),
                    resumed(record, phase::RESTARTING, 0),
                )
                .await;
            // Named once a client can follow it.
            daemon.name_engine_update(&record.operation_id);
            let detail = match record.verify.len() {
                0 => format!("iii {} is up; no worker to wait for", record.to),
                1 => format!("iii {} is up; waiting for 1 worker", record.to),
                n => format!("iii {} is up; waiting for {n} workers", record.to),
            };
            // `current` of `total`: none verified yet, of the workers it waits for, all of them
            // awaited.
            operation
                .emit_count(
                    None,
                    phase::VERIFYING,
                    detail,
                    (0, record.verify.len() as u64),
                    record.verify.clone(),
                )
                .await;
            let snapshot = operation.snapshot_with_events().await;
            let up = timeouts().up;
            let (task_paths, task_record) = (paths.clone(), record.clone());
            on_record(move || {
                restart::update_or(&task_paths, &task_record, |current| {
                    if current.operation_id != task_record.operation_id {
                        return;
                    }
                    current.last_sequence = snapshot.last_sequence;
                    current.last_event = snapshot.last_event;
                    current.events = snapshot.events.unwrap_or_default();
                    if current.phase == Phase::Restarting {
                        current.phase = Phase::Verifying;
                        // The project's up may take long; the verification sets its own
                        // deadline once it is up. Until then a heartbeat says this process
                        // still moves.
                        current.verify_deadline = None;
                        current.up_deadline = Some(record::deadline(up));
                        current.heartbeat = Some(record::now_secs());
                    }
                })
            })
            .await?;
            iii_compose_base::task::spawn(heartbeat(paths.clone(), record.operation_id.clone()));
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
            // Named once a client can follow it.
            daemon.name_engine_update(&record.operation_id);
            if !record.rollback_announced {
                operation
                    .emit(
                        None,
                        phase::ROLLING_BACK,
                        format!("Rolling back to iii {}: {}", record.from, reason(record)),
                    )
                    .await;
                let snapshot = operation.snapshot_with_events().await;
                let (task_paths, task_record) = (paths.clone(), record.clone());
                on_record(move || {
                    restart::update_or(&task_paths, &task_record, |current| {
                        if current.operation_id == task_record.operation_id {
                            current.rollback_announced = true;
                            current.last_sequence = snapshot.last_sequence;
                            current.last_event = snapshot.last_event;
                            current.events = snapshot.events.unwrap_or_default();
                        }
                    })
                })
                .await?;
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
        let (task_paths, task_operation) = (paths.clone(), operation_id.clone());
        let beating = on_record(move || {
            restart::update(&task_paths, |current| {
                if current.operation_id == task_operation
                    && current.phase == Phase::Verifying
                    && current.verify_deadline.is_none()
                {
                    current.heartbeat = Some(record::now_secs());
                }
            })
        })
        .await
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

/// Runs `work` on the record, whose lock it may wait for, on a blocking thread: never on the
/// runtime's own.
async fn on_record<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => Err(ComposeError::EngineUpdateFailed {
            reason: format!("the engine update's record could not be written: {error}"),
        }),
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
        events: record.events.clone(),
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
        "verified": record.verified,
        "excluded": record.excluded,
    })
}

/// Starts waiting for the workers that ran before, once the project is up on the new engine.
/// `ready_in_up` are the workers the up saw register with this engine: one of them that exited
/// cleanly since counts as verified.
pub(crate) fn spawn_verification(
    daemon: &Arc<Daemon>,
    operation: Arc<Operation>,
    resume: &Resume,
    ready_in_up: BTreeSet<String>,
) {
    let Resume::Trial { paths, record } = resume else {
        return;
    };
    let daemon = Arc::clone(daemon);
    let paths = paths.clone();
    let record = record.clone();
    iii_compose_base::task::spawn(async move {
        verify(daemon, operation, paths, record, ready_in_up).await
    });
}

/// The workers `result`'s up saw register with the engine: `ready` in it means they did,
/// whether this up started them or found them running.
pub(crate) fn ready_in(result: &crate::lifecycle::OpResult) -> BTreeSet<String> {
    result
        .containers
        .iter()
        .filter(|container| container.state == ChildStatus::Ready)
        .map(|container| container.container.clone())
        .collect()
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

async fn verify(
    daemon: Arc<Daemon>,
    operation: Arc<Operation>,
    paths: Paths,
    record: Record,
    ready_in_up: BTreeSet<String>,
) {
    let limit = timeouts().verify;
    // The verification's own deadline starts now, once the project is up.
    let deadline = tokio::time::Instant::now() + limit;
    let (task_paths, task_record) = (paths.clone(), record.clone());
    let _ = on_record(move || {
        restart::update_or(&task_paths, &task_record, |current| {
            if current.operation_id == task_record.operation_id && current.phase == Phase::Verifying
            {
                current.verify_deadline = Some(record::deadline(limit));
                // Each start verifies every worker again.
                current.verified.clear();
            }
        })
    })
    .await;
    let mut waiting = record.verify.iter().cloned().collect::<BTreeSet<_>>();
    let mut verified = Vec::<String>::new();
    // Seen registered with this engine, by the up or by a look here.
    let mut seen_ready = ready_in_up;
    let outcome = loop {
        if daemon.stop_requested() {
            break Verified::Stopping;
        }
        let (task_paths, task_record) = (paths.clone(), record.clone());
        if on_record(move || Ok(rolled_back_elsewhere(&task_paths, &task_record)))
            .await
            .unwrap_or(false)
        {
            break Verified::RolledBack;
        }
        if let Ok(states) = states(&daemon, &record.compose_file).await {
            seen_ready.extend(
                states
                    .iter()
                    .filter(|(_, state)| **state == ChildStatus::Ready)
                    .map(|(key, _)| key.clone()),
            );
            let mut failed = None;
            for key in waiting.clone() {
                match standing(
                    &key,
                    states.get(&key),
                    seen_ready.contains(&key),
                    &record.to,
                ) {
                    Standing::Waiting => {}
                    Standing::Done => {
                        waiting.remove(&key);
                        verified.push(key.clone());
                        // In the record before the event: a rollback reports it too.
                        let (task_paths, task_record, task_key) =
                            (paths.clone(), record.clone(), key.clone());
                        let _ = on_record(move || {
                            restart::update_or(&task_paths, &task_record, |current| {
                                if current.operation_id == task_record.operation_id
                                    && current.phase == Phase::Verifying
                                    && !current.verified.contains(&task_key)
                                {
                                    current.verified.push(task_key);
                                }
                            })
                        })
                        .await;
                        let (event, detail) = if states.get(&key) == Some(&ChildStatus::Ready) {
                            (phase::READY, format!("Connected to iii {}", record.to))
                        } else {
                            ("stopped", format!("Exited cleanly on iii {}", record.to))
                        };
                        // `current` of `total`: verified so far, of the workers it waits for,
                        // and those it still awaits.
                        operation
                            .emit_count(
                                Some(&key),
                                event,
                                detail,
                                (verified.len() as u64, record.verify.len() as u64),
                                waiting.iter().cloned().collect(),
                            )
                            .await;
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
    match outcome {
        Verified::Ready => {
            let done = Record {
                verified,
                ..record.clone()
            };
            complete(&daemon, &operation, &paths, &done).await
        }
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

/// Where one worker the update waits for stands, from its state and whether it was seen
/// registered with this engine (`seen_ready`: by the project's up, or by a look of the
/// verification). A worker fails when it failed (a non-zero exit, out of restarts), left the
/// project, or exited before it ever connected; one that exited cleanly after it connected is
/// done.
fn standing(key: &str, state: Option<&ChildStatus>, seen_ready: bool, target: &str) -> Standing {
    match state {
        None => Standing::Failed(format!("{key} is no longer in the project")),
        Some(ChildStatus::Failed) => Standing::Failed(format!("{key} failed on iii {target}")),
        Some(ChildStatus::Ready) => Standing::Done,
        Some(ChildStatus::Stopped) if seen_ready => Standing::Done,
        Some(ChildStatus::Stopped) => {
            Standing::Failed(format!("{key} exited before it connected to iii {target}"))
        }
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
    let snapshot = operation.snapshot_with_events().await;
    let sequence = snapshot.last_sequence + 1;
    let events = snapshot.events.unwrap_or_default();
    // The record says it first: from here neither a restart nor the guard rolls it back. A
    // record that cannot be read cannot say it: the update then rolls back.
    let (task_paths, task_record) = (paths.clone(), record.clone());
    let (task_detail, task_results) = (detail.clone(), results.clone());
    let written = on_record(move || {
        let locked = Locked::acquire(&task_paths)?;
        let Some(mut current) = locked.read()? else {
            return Ok(false);
        };
        if current.operation_id != task_record.operation_id || current.phase != Phase::Verifying {
            return Ok(false);
        }
        current.phase = Phase::Complete;
        current.finished_at = Some(record::now_secs());
        current.last_sequence = sequence;
        current.events = events;
        current.verified = task_record.verified.clone();
        current.outcome = Some(Outcome {
            succeeded: true,
            detail: task_detail,
            results: task_results,
        });
        locked.write(&current)?;
        record::clear_stop(&task_paths);
        Ok(true)
    })
    .await;
    match written {
        Ok(true) => {
            restart::unwatch();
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
    let snapshot = operation.snapshot_with_events().await;
    let (task_paths, task_record, task_reason) =
        (paths.clone(), record.clone(), reason.to_string());
    let rolled = on_record(move || {
        let locked = Locked::acquire(&task_paths)?;
        let mut current = locked
            .read_or(&task_record)?
            .unwrap_or_else(|| task_record.clone());
        current.rollback_announced = true;
        current.last_sequence = snapshot.last_sequence;
        current.last_event = snapshot.last_event.clone();
        current.events = snapshot.events.clone().unwrap_or_default();
        let rolled = restart::roll_back_locked(&locked, &mut current, &task_reason, true);
        if let Err(error) = &rolled {
            // Nothing could go back: this engine keeps running rather than none, and the
            // record says the update ended, so nothing rolls it back later.
            let detail = format!("could not roll back to iii {}: {error}", task_record.from);
            current.phase = Phase::Failed;
            current.finished_at = Some(record::now_secs());
            current.last_sequence = snapshot.last_sequence + 1;
            current.outcome = Some(Outcome {
                succeeded: false,
                detail,
                results: results(&current, true),
            });
            if let Err(error) = locked.write(&current) {
                // Left saying `rolling-back`, the record would have the guard or a later start
                // take this binary for the old one: without it, nothing acts on the update.
                crate::report::daemon_line(
                    &format!("engine update: could not end the update in its record: {error}"),
                    true,
                );
                let _ = std::fs::remove_file(&task_paths.record);
            }
        }
        rolled.map(|()| current)
    })
    .await;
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
            restart::unwatch();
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
    let (task_paths, task_record) = (paths.clone(), record.clone());
    let settled = on_record(move || settle(&task_paths, &task_record, sequence)).await;
    restart::unwatch();
    match settled {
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
    let settled = settle_locked(&locked, fallback, sequence)?;
    drop(locked);
    if let Some((_, record)) = &settled {
        drop_backup(paths, record);
    }
    Ok(settled.map(|(outcome, _)| outcome))
}

/// [`settle`], under a lock the caller holds, leaving the saved files for the caller to drop
/// ([`drop_backup`]). Answers the outcome and the record as written.
pub(crate) fn settle_locked(
    locked: &Locked,
    fallback: &Record,
    sequence: u64,
) -> Result<Option<(Outcome, Record)>> {
    let Some(mut record) = locked.read_or(fallback)? else {
        return Ok(None);
    };
    if record.operation_id != fallback.operation_id || record.phase != Phase::RollingBack {
        return Ok(None);
    }
    let mut detail = format!("rolled back to {}: {}", record.from, reason(&record));
    if let Some(why) = &record.restore_failed {
        detail = format!("{detail}; {why}");
    }
    let outcome = Outcome {
        succeeded: false,
        detail,
        results: results(&record, false),
    };
    record.phase = Phase::Failed;
    record.finished_at = Some(record::now_secs());
    record.last_sequence = sequence;
    record.outcome = Some(outcome.clone());
    if record::stop_marked(locked.paths(), &record.operation_id) {
        record.no_restart = true;
    }
    locked.write(&record)?;
    record::clear_stop(locked.paths());
    Ok(Some((outcome, record)))
}

/// Drops the files an ended update saved, unless its binary could not be put back: the saved
/// copy is then the only old binary left, and may be what runs.
pub(crate) fn drop_backup(paths: &Paths, record: &Record) {
    if record.restore_failed.is_none() {
        let _ = std::fs::remove_dir_all(&paths.backup);
    }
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
    fn a_worker_fails_by_failing_leaving_or_exiting_before_it_connected() {
        let target = "0.28.1";
        for seen_ready in [false, true] {
            assert_eq!(
                standing("api", Some(&ChildStatus::Starting), seen_ready, target),
                Standing::Waiting
            );
            assert_eq!(
                standing("api", Some(&ChildStatus::Restarting), seen_ready, target),
                Standing::Waiting
            );
            assert_eq!(
                standing("api", Some(&ChildStatus::Ready), seen_ready, target),
                Standing::Done
            );
            assert_eq!(
                standing("api", Some(&ChildStatus::Failed), seen_ready, target),
                Standing::Failed("api failed on iii 0.28.1".into())
            );
            assert_eq!(
                standing("api", None, seen_ready, target),
                Standing::Failed("api is no longer in the project".into())
            );
        }
        assert_eq!(
            standing("api", Some(&ChildStatus::Stopped), true, target),
            Standing::Done,
            "an exit 0 after it connected to this engine is not a failure"
        );
        assert_eq!(
            standing("api", Some(&ChildStatus::Stopped), false, target),
            Standing::Failed("api exited before it connected to iii 0.28.1".into()),
            "ready before the update proves nothing about this engine"
        );
    }

    /// `ready` in the up's results means the worker registered with this engine: `project.up`
    /// reports it only after the registration it waited for, or for one it found running.
    #[test]
    fn the_ups_ready_workers_count_as_connected() {
        use crate::lifecycle::{ContainerResult, OpResult, OpStatus};
        let result = OpResult {
            operation_id: "up".into(),
            status: OpStatus::Failed,
            changed: true,
            containers: [
                ("api", ChildStatus::Ready),
                ("job", ChildStatus::Failed),
                ("web", ChildStatus::Stopped),
            ]
            .into_iter()
            .map(|(key, state)| ContainerResult {
                container: key.into(),
                state,
                changed: true,
                error: None,
            })
            .collect(),
            primary_error: None,
        };
        assert_eq!(ready_in(&result), BTreeSet::from(["api".to_string()]));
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
        let refused = on_startup(&file, true, || false).unwrap_err();
        assert_eq!(refused.code(), "ENGINE_UPDATE_RUNNING", "{refused}");
        assert_eq!(
            std::fs::read(&paths.record).unwrap(),
            before_other,
            "untouched"
        );

        // Once that process is gone, the record is this start's to take up.
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        let resumed = on_startup(&file, true, || false).unwrap();
        assert!(matches!(resumed, Some(Resume::Trial { .. })), "{resumed:?}");
        let _ = before;
        let _ = std::fs::remove_dir_all(project.path().join(".iii"));
    }

    // Unix only: Windows refuses every engine update before it touches a file.
    #[cfg(unix)]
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
            serde_json::json!({
                "engine": {"from": "0.28.0", "to": "0.28.1"},
                "workers": [],
                "verified": [],
                "excluded": [],
            })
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

    #[test]
    fn the_results_name_the_workers_verified_and_those_left_out_on_either_ending() {
        let state = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(state.path());
        let mut rolling = at(Phase::RollingBack);
        rolling.reason = Some("db failed on iii 0.28.1".into());
        rolling.verify = vec!["api".into(), "db".into()];
        rolling.verified = vec!["api".into()];
        rolling.excluded = vec![
            record::Excluded {
                key: "cron".into(),
                reason: record::ExcludedReason::NotReady,
                detail: "cron was stopped before the update".into(),
            },
            record::Excluded {
                key: "legacy".into(),
                reason: record::ExcludedReason::Incompatible,
                detail: "legacy stays as it is: no version runs on iii 0.28.1".into(),
            },
        ];
        // Through the record, as a rollback another process settles reads it.
        Locked::acquire(&paths).unwrap().write(&rolling).unwrap();
        let read = Locked::acquire(&paths).unwrap().read().unwrap().unwrap();
        assert_eq!(read.verified, rolling.verified);
        assert_eq!(read.excluded, rolling.excluded);
        let excluded = serde_json::json!([
            {"key": "cron", "reason": "not-ready", "detail": "cron was stopped before the update"},
            {
                "key": "legacy",
                "reason": "incompatible",
                "detail": "legacy stays as it is: no version runs on iii 0.28.1",
            },
        ]);
        let failed = settle(&paths, &rolling, 9).unwrap().unwrap();
        assert_eq!(failed.results["verified"], serde_json::json!(["api"]));
        assert_eq!(failed.results["excluded"], excluded);

        let mut stayed = rolling.clone();
        stayed.phase = Phase::Complete;
        stayed.verified = vec!["db".into(), "api".into()];
        let complete = results(&stayed, true);
        assert_eq!(complete["verified"], serde_json::json!(["db", "api"]));
        assert_eq!(complete["excluded"], excluded);

        // A record written without them (an earlier build of this update) reads as none.
        let mut bare = serde_json::to_value(at(Phase::Verifying)).unwrap();
        let fields = bare.as_object_mut().unwrap();
        assert!(!fields.contains_key("verified") && !fields.contains_key("excluded"));
        let bare: Record = serde_json::from_value(bare).unwrap();
        assert!(bare.verified.is_empty() && bare.excluded.is_empty());
        assert_eq!(results(&bare, false)["verified"], serde_json::json!([]));
    }

    /// A stop that reached the record as the old daemon `exec`ed into the new binary (the same
    /// pid): the new binary puts the old files back, ends the update, and serves nothing.
    // Unix only: Windows refuses every engine update before it touches a file.
    #[cfg(unix)]
    #[test]
    fn a_stop_that_reached_only_the_record_ends_the_update_on_the_next_binary() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("worker-compose.yaml");
        std::fs::write(&file, "new compose\n").unwrap();
        let file = file.canonicalize().unwrap();
        let lock = crate::lockfile::lock_path(&file);
        std::fs::write(&lock, "new lock\n").unwrap();
        let exe = project.path().join("iii");
        std::fs::write(&exe, b"new binary").unwrap();
        let paths = Paths::for_project(&file);
        std::fs::create_dir_all(&paths.backup).unwrap();
        std::fs::write(paths.old_binary(), b"old binary").unwrap();
        std::fs::write(paths.old_compose(), "old compose\n").unwrap();
        std::fs::write(paths.old_lock(), "old lock\n").unwrap();
        let mut stopped = at(Phase::Restarting);
        stopped.restart_deadline = record::deadline(Duration::from_secs(60));
        stopped.compose_file = file.clone();
        stopped.lock_file = lock.clone();
        stopped.exe_path = exe.clone();
        stopped.from = "0.0.1".into();
        stopped.to = current_version();
        stopped.claim();
        stopped.no_restart = true;
        Locked::acquire(&paths).unwrap().write(&stopped).unwrap();

        let resumed = on_startup(&file, true, || false).unwrap();
        assert!(matches!(resumed, Some(Resume::Stopped)), "{resumed:?}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old binary");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old compose\n");
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "old lock\n");
        let ended = Locked::acquire(&paths).unwrap().read().unwrap().unwrap();
        assert_eq!(ended.phase, Phase::Failed);
        assert_eq!(
            ended.outcome.unwrap().detail,
            format!("rolled back to 0.0.1: {}", restart::STOPPED_BEFORE_SWAP)
        );
        assert!(!paths.backup.exists());
        let _ = std::fs::remove_dir_all(project.path().join(".iii"));
    }

    /// A binary that cannot be put back (here a read-only directory) does not fail every start:
    /// the file and lock go back, and the old engine runs from its saved copy.
    #[cfg(unix)]
    #[test]
    fn a_binary_that_cannot_be_put_back_runs_from_its_saved_copy() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            return; // root writes into a read-only directory
        }
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("worker-compose.yaml");
        std::fs::write(&file, "new compose\n").unwrap();
        let state = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(state.path());
        std::fs::create_dir_all(&paths.backup).unwrap();
        std::fs::write(paths.old_binary(), b"old binary").unwrap();
        std::fs::write(paths.old_compose(), "old compose\n").unwrap();
        let bin = project.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let exe = bin.join("iii");
        std::fs::write(&exe, b"new binary").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();

        // On the way back from a failed trial.
        let mut written = at(Phase::Verifying);
        written.exe_path = exe.clone();
        written.compose_file = file.clone();
        written.lock_file = project.path().join("worker-compose.lock");
        written.lock_existed = false;
        let locked = Locked::acquire(&paths).unwrap();
        locked.write(&written).unwrap();
        let mut record = written.clone();
        restart::roll_back_locked(&locked, &mut record, "api failed on iii 0.28.1", false).unwrap();
        assert_eq!(
            std::fs::read(&exe).unwrap(),
            b"new binary",
            "the directory is read-only"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old compose\n");
        let why = record
            .restore_failed
            .clone()
            .expect("the reason is recorded");
        assert!(why.contains("runs from its saved copy"), "{why}");
        assert_eq!(
            restart::rollback_binary(&paths, &record),
            paths.old_binary()
        );
        let (outcome, _) = settle_locked(&locked, &record, 9).unwrap().unwrap();
        assert!(
            outcome
                .detail
                .starts_with("rolled back to 0.28.0: api failed on iii 0.28.1; iii could not"),
            "{}",
            outcome.detail
        );
        drop(locked);
        drop_backup(&paths, &record);
        assert!(
            paths.old_binary().is_file(),
            "the only old binary left stays"
        );

        // A damaged record on the new binary: the same, from what was saved.
        std::fs::write(&file, "new compose\n").unwrap();
        let recovery = recover_files(&paths, &file, &exe).unwrap().unwrap();
        assert!(recovery.binary_changed);
        assert!(recovery.restore_failed.is_some());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old compose\n");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A project whose update saved `old` binary, file and lock, with `exe` and the files as
    /// the update left them.
    struct Stopped {
        _project: tempfile::TempDir,
        file: std::path::PathBuf,
        lock: std::path::PathBuf,
        exe: std::path::PathBuf,
        paths: Paths,
    }

    impl Stopped {
        fn new(exe_bytes: &[u8]) -> Self {
            let project = tempfile::tempdir().unwrap();
            let file = project.path().join("worker-compose.yaml");
            std::fs::write(&file, "new compose\n").unwrap();
            let file = file.canonicalize().unwrap();
            let lock = crate::lockfile::lock_path(&file);
            std::fs::write(&lock, "new lock\n").unwrap();
            let exe = project.path().join("iii");
            std::fs::write(&exe, exe_bytes).unwrap();
            let paths = Paths::for_project(&file);
            std::fs::create_dir_all(&paths.backup).unwrap();
            std::fs::write(paths.old_binary(), b"old binary").unwrap();
            std::fs::write(paths.old_compose(), "old compose\n").unwrap();
            std::fs::write(paths.old_lock(), "old lock\n").unwrap();
            Self {
                _project: project,
                file,
                lock,
                exe,
                paths,
            }
        }

        /// A record of this project's update, its daemon gone (pid 0: never alive).
        fn record(&self, phase: Phase, from: &str, to: &str) -> Record {
            let mut record = at(phase);
            record.restart_deadline = record::deadline(Duration::from_secs(60));
            record.compose_file = self.file.clone();
            record.lock_file = self.lock.clone();
            record.lock_existed = true;
            record.exe_path = self.exe.clone();
            record.from = from.into();
            record.to = to.into();
            record.pid = 0;
            record.pid_birth = None;
            record
        }

        fn write(&self, record: &Record) {
            Locked::acquire(&self.paths).unwrap().write(record).unwrap();
        }

        fn read(&self) -> Record {
            Locked::acquire(&self.paths)
                .unwrap()
                .read()
                .unwrap()
                .unwrap()
        }
    }

    impl Drop for Stopped {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self._project.path().join(".iii"));
        }
    }

    // Unix only: Windows refuses every engine update before it touches a file.
    #[cfg(unix)]
    #[test]
    fn a_recorded_stop_ends_the_update_on_any_start_without_serving() {
        let this = current_version();
        // This start is the new binary, or the old one; the stop is in the record, or only
        // marked beside it; the update was restarting (before the new binary counted a start,
        // or counted once), verifying, or already rolling back. The daemon that was stopped is
        // gone: this is another process.
        for (from, to) in [("0.0.1", this.as_str()), (this.as_str(), "99.0.0")] {
            for (phase, attempts) in [
                (Phase::Restarting, 0),
                (Phase::Restarting, 1),
                (Phase::Verifying, 1),
                (Phase::RollingBack, 1),
            ] {
                for marked in [false, true] {
                    let new_binary = to == this;
                    let case = Stopped::new(if new_binary {
                        b"new binary"
                    } else {
                        b"old binary"
                    });
                    let mut stopped = case.record(phase, from, to);
                    stopped.attempts = attempts;
                    if phase == Phase::RollingBack {
                        stopped.reason = Some("api failed".into());
                    }
                    if marked {
                        record::mark_stop(&case.paths, &stopped.operation_id);
                    } else {
                        stopped.no_restart = true;
                    }
                    case.write(&stopped);
                    let label = format!("{from} -> {to}, {phase:?} ({attempts}), marked {marked}");

                    let resumed = on_startup(&case.file, true, || false).unwrap();
                    assert!(
                        matches!(resumed, Some(Resume::Stopped)),
                        "{label}: {resumed:?}"
                    );
                    assert_eq!(std::fs::read(&case.exe).unwrap(), b"old binary", "{label}");
                    assert_eq!(
                        std::fs::read_to_string(&case.file).unwrap(),
                        "old compose\n",
                        "{label}"
                    );
                    assert_eq!(
                        std::fs::read_to_string(&case.lock).unwrap(),
                        "old lock\n",
                        "{label}"
                    );
                    let ended = case.read();
                    assert_eq!(ended.phase, Phase::Failed, "{label}");
                    assert!(ended.no_restart, "{label}");
                    let reason = match (phase, attempts) {
                        (Phase::RollingBack, _) => "api failed",
                        (Phase::Restarting, 0) => restart::STOPPED_BEFORE_SWAP,
                        _ => restart::STOPPED_ON_TRIAL,
                    };
                    assert_eq!(
                        ended.outcome.unwrap().detail,
                        format!("rolled back to {from}: {reason}"),
                        "{label}"
                    );
                    assert!(!case.paths.backup.exists(), "{label}");
                    assert!(!case.paths.stop().exists(), "{label}: the marker is gone");
                    // The next start finds the update ended, and serves.
                    let next = on_startup(&case.file, true, || false).unwrap();
                    assert!(matches!(next, Some(Resume::Finished { .. })), "{label}");
                }
            }
        }
    }

    #[test]
    fn a_stop_with_no_saved_binary_starts_the_new_one_neither() {
        let case = Stopped::new(b"new binary");
        std::fs::remove_file(case.paths.old_binary()).unwrap();
        let mut stopped = case.record(Phase::Verifying, "0.0.1", &current_version());
        stopped.attempts = 1;
        stopped.no_restart = true;
        case.write(&stopped);

        let resumed = on_startup(&case.file, true, || false).unwrap();
        assert!(matches!(resumed, Some(Resume::Stopped)), "{resumed:?}");
        let ended = case.read();
        assert_eq!(ended.phase, Phase::Failed);
        assert!(
            ended.outcome.unwrap().detail.starts_with(
                "abandoned: could not roll back to iii 0.0.1: its saved binary is gone"
            )
        );
    }

    // Unix only: Windows refuses every engine update before it touches a file.
    #[cfg(unix)]
    #[test]
    fn a_binary_left_unrestored_is_put_back_by_the_next_start() {
        // Writable now: the old binary goes back at the daemon's path, which starts.
        let case = Stopped::new(b"new binary");
        let mut ended = case.record(Phase::Failed, "0.0.1", "0.0.2");
        ended.restore_failed = Some("a full disk".into());
        case.write(&ended);
        let locked = Locked::acquire(&case.paths).unwrap();
        let mut record = ended.clone();
        assert_eq!(put_back(&locked, &case.paths, &mut record), case.exe);
        drop(locked);
        assert_eq!(std::fs::read(&case.exe).unwrap(), b"old binary");
        assert_eq!(case.read().restore_failed, None);
        assert!(!case.paths.backup.exists());

        // Still not writable: the saved copy starts, and stays.
        #[cfg(unix)]
        if !nix::unistd::geteuid().is_root() {
            use std::os::unix::fs::PermissionsExt;
            let case = Stopped::new(b"new binary");
            let mut ended = case.record(Phase::Failed, "0.0.1", "0.0.2");
            ended.restore_failed = Some("a full disk".into());
            case.write(&ended);
            let dir = case.exe.parent().unwrap().to_path_buf();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let locked = Locked::acquire(&case.paths).unwrap();
            let mut record = ended.clone();
            let binary = put_back(&locked, &case.paths, &mut record);
            drop(locked);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(binary, case.paths.old_binary());
            assert_eq!(std::fs::read(&case.exe).unwrap(), b"new binary");
            let why = case.read().restore_failed.unwrap();
            assert!(why.contains("kept until iii 0.0.1 is back there"), "{why}");
            assert!(case.paths.old_binary().is_file());
        }
    }

    #[test]
    fn a_saved_binary_that_is_the_only_good_one_is_kept() {
        // Long ended, rolled back, the old binary never put back: this start (the old version,
        // from its saved copy) keeps the record and the copy while the new binary is at the path.
        let case = Stopped::new(b"new binary");
        let mut ended = case.record(Phase::Failed, &current_version(), "99.0.0");
        ended.finished_at = Some(1);
        ended.restore_failed = Some("a full disk".into());
        case.write(&ended);
        let resumed = on_startup(&case.file, true, || false).unwrap();
        assert!(
            matches!(resumed, Some(Resume::Finished { .. })),
            "{resumed:?}"
        );
        assert!(case.paths.record.exists() && case.paths.old_binary().is_file());

        // Put back by hand since: both go.
        std::fs::write(&case.exe, b"old binary").unwrap();
        assert!(on_startup(&case.file, true, || false).unwrap().is_none());
        assert!(!case.paths.record.exists());
        assert!(!case.paths.backup.exists());
    }

    #[test]
    fn a_stop_on_the_old_binary_with_its_saved_copy_gone_puts_the_files_back_and_serves_nothing() {
        let case = Stopped::new(b"old binary");
        std::fs::remove_file(case.paths.old_binary()).unwrap();
        let mut stopped = case.record(Phase::Verifying, &current_version(), "99.0.0");
        stopped.attempts = 1;
        stopped.no_restart = true;
        case.write(&stopped);

        let resumed = on_startup(&case.file, true, || false).unwrap();
        assert!(matches!(resumed, Some(Resume::Stopped)), "{resumed:?}");
        assert_eq!(std::fs::read(&case.exe).unwrap(), b"old binary");
        assert_eq!(
            std::fs::read_to_string(&case.file).unwrap(),
            "old compose\n"
        );
        assert_eq!(std::fs::read_to_string(&case.lock).unwrap(), "old lock\n");
        let ended = case.read();
        assert_eq!(ended.phase, Phase::Failed);
        assert!(ended.no_restart);
        assert_eq!(
            ended.outcome.unwrap().detail,
            format!(
                "rolled back to {}: {}",
                current_version(),
                restart::STOPPED_ON_TRIAL
            )
        );
    }

    #[test]
    fn a_stop_while_the_old_binary_puts_its_files_back_serves_nothing() {
        // The old binary finishes a rollback the guard recorded; the stop comes while it puts
        // the file and the lock back, after the first look found none.
        let case = Stopped::new(b"old binary");
        let mut rolling = case.record(Phase::RollingBack, &current_version(), "99.0.0");
        rolling.attempts = 1;
        rolling.reason = Some("api failed".into());
        case.write(&rolling);
        let looks = std::cell::Cell::new(0);
        let resumed = on_startup(&case.file, true, || {
            looks.set(looks.get() + 1);
            looks.get() > 1
        })
        .unwrap();
        assert!(matches!(resumed, Some(Resume::Stopped)), "{resumed:?}");
        assert_eq!(looks.get(), 2, "looked again once the files were back");
        assert_eq!(
            std::fs::read_to_string(&case.file).unwrap(),
            "old compose\n"
        );
        assert_eq!(std::fs::read_to_string(&case.lock).unwrap(), "old lock\n");
        let ended = case.read();
        assert_eq!(ended.phase, Phase::Failed);
        assert!(ended.no_restart);
        assert_eq!(
            ended.outcome.unwrap().detail,
            format!("rolled back to {}: api failed", current_version())
        );
        assert!(!case.paths.backup.exists());
    }

    #[test]
    fn the_old_binary_started_again_before_the_swap_puts_the_files_back_and_serves() {
        // `kill -9` of the old daemon after the record and the new files, before the swap: a
        // supervisor (or a start by hand) runs the old binary again, with no stop recorded.
        let case = Stopped::new(b"old binary");
        let restarting = case.record(Phase::Restarting, &current_version(), "99.0.0");
        case.write(&restarting);
        let resumed = on_startup(&case.file, true, || false).unwrap();
        restart::unwatch();
        let Some(Resume::RolledBack { record, .. }) = resumed else {
            panic!("{resumed:?}");
        };
        assert_eq!(
            record.reason.as_deref(),
            Some(
                format!(
                    "iii {} started again before iii 99.0.0 was verified",
                    current_version()
                )
                .as_str()
            )
        );
        assert_eq!(
            std::fs::read_to_string(&case.file).unwrap(),
            "old compose\n"
        );
        assert_eq!(std::fs::read_to_string(&case.lock).unwrap(), "old lock\n");
        let current = case.read();
        assert_eq!(current.phase, Phase::RollingBack);
        assert_eq!(
            current.pid,
            std::process::id(),
            "this start serves and ends it"
        );
    }

    #[test]
    fn with_no_guard_the_next_start_takes_the_update_up() {
        // The guard died and the new binary crashed: nothing rolled back. The next start of the
        // new binary counts its attempt and goes on verifying...
        let case = Stopped::new(b"new binary");
        let mut crashed = case.record(Phase::Verifying, "0.0.1", &current_version());
        crashed.attempts = 1;
        crashed.verify_deadline = Some(record::deadline(Duration::from_secs(60)));
        case.write(&crashed);
        let resumed = on_startup(&case.file, true, || false).unwrap();
        restart::unwatch();
        assert!(
            matches!(&resumed, Some(Resume::Trial { record, .. }) if record.attempts == 2),
            "{resumed:?}"
        );
        assert_eq!(case.read().attempts, 2);
        // ... and one past its attempts or its deadlines rolls back (and `exec`s the old one).
        let mut spent = case.read();
        spent.attempts = MAX_ATTEMPTS;
        assert!(matches!(
            decide(&spent, &current_version(), record::now_secs()),
            Decision::RollBack(reason) if reason.contains("after 3 attempts")
        ));
        let mut late = case.read();
        late.verify_deadline = Some(record::now_secs() - 1);
        assert!(matches!(
            decide(&late, &current_version(), record::now_secs()),
            Decision::RollBack(reason) if reason.contains("in time")
        ));
    }

    #[test]
    fn a_start_that_abandons_the_update_keeps_a_saved_binary_that_is_the_only_good_one() {
        // The rollback could not put the old binary back, and that daemon is gone; a third
        // version is started at the daemon's path. The update is abandoned, but the saved copy
        // stays with the record that says why.
        let case = Stopped::new(b"third binary");
        let mut rolling = case.record(Phase::RollingBack, "0.0.1", "0.0.2");
        rolling.attempts = 1;
        rolling.reason = Some("api failed".into());
        rolling.restore_failed = Some("a full disk".into());
        case.write(&rolling);
        assert!(on_startup(&case.file, true, || false).unwrap().is_none());
        let ended = case.read();
        assert_eq!(ended.phase, Phase::Failed);
        assert!(ended.outcome.unwrap().detail.starts_with("abandoned: "));
        assert_eq!(ended.restore_failed.as_deref(), Some("a full disk"));
        assert_eq!(
            std::fs::read(case.paths.old_binary()).unwrap(),
            b"old binary"
        );
        assert_eq!(std::fs::read(&case.exe).unwrap(), b"third binary");

        // A rollback recorded but never carried out: the guard died before it put anything
        // back, so iii 0.0.1 is only in its saved copy. `decide` abandons for a third version,
        // and the copy stays, with a record that says why.
        assert!(matches!(
            decide(&case.record(Phase::RollingBack, "0.0.1", "0.0.2"), "0.0.3", NOW),
            Decision::Abandon(reason) if reason.contains("started instead of iii 0.0.1 or iii 0.0.2")
        ));
        let case = Stopped::new(b"third binary");
        let mut unrestored = case.record(Phase::RollingBack, "0.0.1", "0.0.2");
        unrestored.attempts = 1;
        unrestored.reason = Some("api failed".into());
        case.write(&unrestored);
        assert!(on_startup(&case.file, true, || false).unwrap().is_none());
        let ended = case.read();
        assert_eq!(ended.phase, Phase::Failed);
        let why = ended.restore_failed.clone().unwrap();
        assert!(
            why.starts_with("iii 0.0.1 was not back at") && why.contains("is kept until it is"),
            "{why}"
        );
        assert!(ended.outcome.unwrap().detail.ends_with(&why));
        assert_eq!(
            std::fs::read(case.paths.old_binary()).unwrap(),
            b"old binary"
        );
        // The record and the copy stay past a day while that binary is not back...
        let mut old_enough = case.read();
        old_enough.finished_at = Some(1);
        case.write(&old_enough);
        assert!(matches!(
            on_startup(&case.file, true, || false).unwrap(),
            Some(Resume::Finished { .. })
        ));
        assert!(case.paths.old_binary().is_file());
        // ... and go once it is.
        std::fs::write(&case.exe, b"old binary").unwrap();
        assert!(on_startup(&case.file, true, || false).unwrap().is_none());
        assert!(!case.paths.record.exists() && !case.paths.backup.exists());

        // The old binary is back at the path (a rollback that finished its install): nothing to
        // keep, and abandoning drops the saved files as before.
        let case = Stopped::new(b"old binary");
        let mut rolled = case.record(Phase::RollingBack, "0.0.1", "0.0.2");
        rolled.attempts = 1;
        rolled.reason = Some("api failed".into());
        case.write(&rolled);
        assert!(on_startup(&case.file, true, || false).unwrap().is_none());
        assert_eq!(case.read().restore_failed, None);
        assert!(!case.paths.backup.exists());
    }
}
