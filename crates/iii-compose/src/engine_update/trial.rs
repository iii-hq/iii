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
    MAX_ATTEMPTS, RESTART_TIMEOUT, VERIFY_TIMEOUT, current_version, phase,
    record::{self, Locked, Outcome, Paths, Phase, Record},
    restart::{self, RestartPlan},
};
use crate::{
    daemon::Daemon,
    error::Result,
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
                RESTART_TIMEOUT.as_secs()
            ));
        }
        if record.phase == Phase::Verifying
            && record
                .verify_deadline
                .is_some_and(|deadline| now > deadline)
        {
            return Decision::RollBack(format!(
                "iii {} did not verify its workers in time",
                record.to
            ));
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

/// Reads the record of `file`'s project before anything starts. The new binary counts its
/// attempt here, so a crash loop under a supervisor rolls back by itself; out of attempts or
/// time, it puts the old binary back and `exec`s it, and does not return.
pub(crate) fn on_startup(file: &Path, start: bool) -> Result<Option<Resume>> {
    if !start {
        return Ok(None);
    }
    // As `ComposeFile::load` names it, which is how the old daemon named it.
    let file = std::fs::canonicalize(file)
        .or_else(|_| std::path::absolute(file))
        .unwrap_or_else(|_| file.to_path_buf());
    let paths = Paths::for_project(&file);
    if !paths.record.exists() {
        return Ok(None);
    }
    let locked = Locked::acquire(&paths)?;
    let Some(mut record) = locked.read()? else {
        return Ok(None);
    };
    if record.compose_file != file {
        return Ok(None);
    }
    let now = record::now_secs();
    match decide(&record, &current_version(), now) {
        Decision::Forget => {
            let _ = std::fs::remove_file(&paths.record);
            Ok(None)
        }
        Decision::Finished => Ok(Some(Resume::Finished { record })),
        Decision::Continue => {
            record.attempts += 1;
            record.pid = std::process::id();
            locked.write(&record)?;
            crash_for_tests();
            Ok(Some(Resume::Trial { paths, record }))
        }
        Decision::RollBack(reason) => {
            crate::report::daemon_line(&format!("engine update: rolling back: {reason}"), true);
            restart::roll_back_locked(&locked, &mut record, &reason, false)?;
            drop(locked);
            Err(restart::exec_recorded(&paths))
        }
        Decision::RolledBack(reason) => {
            if let Some(reason) = reason {
                // This binary is already the old one; its file and lock go back with it.
                restart::restore_project(&paths, &record)?;
                record.reason = Some(reason);
                record.rollback_announced = false;
                record.phase = Phase::RollingBack;
            }
            record.pid = std::process::id();
            locked.write(&record)?;
            Ok(Some(Resume::RolledBack { paths, record }))
        }
        Decision::Abandon(reason) => {
            crate::report::daemon_line(&format!("engine update abandoned: {reason}"), true);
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
            Ok(None)
        }
    }
}

/// A debug build stops right after it counted its attempt when the tests ask: the crash loop a
/// supervisor runs, without a broken build. Release builds have no such switch.
fn crash_for_tests() {
    #[cfg(debug_assertions)]
    if std::env::var("III_TEST_ENGINE_UPDATE_CRASH").as_deref() == Ok("after-hook") {
        eprintln!("[compose] III_TEST_ENGINE_UPDATE_CRASH=after-hook: exiting on purpose");
        std::process::exit(70);
    }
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
            restart::update(paths, |current| {
                if current.operation_id != record.operation_id {
                    return;
                }
                current.last_sequence = snapshot.last_sequence;
                current.last_event = snapshot.last_event;
                if current.phase == Phase::Restarting {
                    current.phase = Phase::Verifying;
                    // Until the project is up; the verification sets its own deadline then.
                    current.verify_deadline =
                        Some(record::deadline(RESTART_TIMEOUT + VERIFY_TIMEOUT));
                }
            })?;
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
                restart::update(paths, |current| {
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

async fn verify(daemon: Arc<Daemon>, operation: Arc<Operation>, paths: Paths, record: Record) {
    let deadline = tokio::time::Instant::now() + VERIFY_TIMEOUT;
    let _ = restart::update(&paths, |current| {
        if current.operation_id == record.operation_id && current.phase == Phase::Verifying {
            current.verify_deadline = Some(record::deadline(VERIFY_TIMEOUT));
        }
    });
    let mut waiting = record.verify.iter().cloned().collect::<BTreeSet<_>>();
    let verified = loop {
        if daemon.stop_requested() {
            break Verified::Stopping;
        }
        if rolled_back_elsewhere(&paths, &record.operation_id) {
            break Verified::RolledBack;
        }
        if let Ok(states) = states(&daemon, &record.compose_file).await {
            if let Some(failed) = verify_step(&waiting, &states, &record.to) {
                break Verified::Failed(failed);
            }
            for key in waiting.clone() {
                if states.get(&key) == Some(&ChildStatus::Ready) {
                    waiting.remove(&key);
                    operation
                        .emit(
                            Some(&key),
                            phase::READY,
                            format!("Connected to iii {}", record.to),
                        )
                        .await;
                }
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
                VERIFY_TIMEOUT.as_secs()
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

/// The first worker of `waiting` that can no longer connect, as a reason.
fn verify_step(
    waiting: &BTreeSet<String>,
    states: &BTreeMap<String, ChildStatus>,
    target: &str,
) -> Option<String> {
    waiting.iter().find_map(|key| match states.get(key) {
        None => Some(format!("{key} is no longer in the project")),
        Some(ChildStatus::Failed) => Some(format!("{key} failed on iii {target}")),
        Some(ChildStatus::Stopped) => Some(format!("{key} stopped on iii {target}")),
        Some(_) => None,
    })
}

fn rolled_back_elsewhere(paths: &Paths, operation_id: &str) -> bool {
    Locked::acquire(paths)
        .and_then(|locked| locked.read())
        .ok()
        .flatten()
        .is_some_and(|record| {
            record.operation_id == operation_id && record.phase == Phase::RollingBack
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
    // The record says it first: from here neither a restart nor the guard rolls it back.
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
/// back, and the old binary starts.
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
        let mut current =
            locked
                .read()?
                .ok_or_else(|| crate::ComposeError::EngineUpdateFailed {
                    reason: format!("{} disappeared", paths.record.display()),
                })?;
        restart::roll_back_locked(&locked, &mut current, reason, true)?;
        current.rollback_announced = true;
        current.last_sequence = snapshot.last_sequence;
        current.last_event = snapshot.last_event.clone();
        locked.write(&current)
    });
    if let Err(error) = rolled {
        // The old binary could not go back: this engine keeps running rather than none.
        let detail = format!("could not roll back to iii {}: {error}", record.from);
        crate::report::daemon_line(&format!("engine update: {detail}"), true);
        operation.finish(OperationStatus::Failed, detail).await;
        daemon.set_engine_update_running(false);
        return;
    }
    restart::request(RestartPlan::Rollback {
        paths: paths.clone(),
    });
    daemon.request_restart().await;
}

/// The old engine is back and its project is up: the operation ends as rolled back.
pub(crate) async fn finish_rolled_back(daemon: &Daemon, operation: &Operation, resume: &Resume) {
    let Resume::RolledBack { paths, record } = resume else {
        return;
    };
    let sequence = operation.snapshot().await.last_sequence + 1;
    match settle(paths, &record.operation_id, sequence) {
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
pub(crate) fn settle_rolled_back(paths: &Paths, operation_id: &str) -> Result<()> {
    let sequence = Locked::acquire(paths)?
        .read()?
        .map(|record| record.last_sequence + 1)
        .unwrap_or_default();
    settle(paths, operation_id, sequence).map(|_| ())
}

/// Ends a rollback in the record, once: the outcome, when it was still rolling back.
fn settle(paths: &Paths, operation_id: &str, sequence: u64) -> Result<Option<Outcome>> {
    let locked = Locked::acquire(paths)?;
    let Some(mut record) = locked.read()? else {
        return Ok(None);
    };
    if record.operation_id != operation_id || record.phase != Phase::RollingBack {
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
    fn only_a_worker_that_was_ready_and_now_fails_stops_the_verification() {
        let waiting = BTreeSet::from(["api".to_string(), "queue".to_string()]);
        let mut states = BTreeMap::from([
            ("api".to_string(), ChildStatus::Starting),
            ("queue".to_string(), ChildStatus::Restarting),
            // Failed before the update, so it is not waited for.
            ("mail".to_string(), ChildStatus::Failed),
        ]);
        assert_eq!(verify_step(&waiting, &states, "0.28.1"), None);
        states.insert("queue".to_string(), ChildStatus::Failed);
        assert_eq!(
            verify_step(&waiting, &states, "0.28.1").as_deref(),
            Some("queue failed on iii 0.28.1")
        );
        states.remove("api");
        assert_eq!(
            verify_step(&waiting, &states, "0.28.1").as_deref(),
            Some("api is no longer in the project")
        );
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

        let outcome = settle(&paths, "op", 9).unwrap().unwrap();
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
        assert!(settle(&paths, "op", 10).unwrap().is_none(), "only once");

        let mut stayed = written.clone();
        stayed.phase = Phase::Complete;
        assert_eq!(
            results(&stayed, true)["workers"],
            serde_json::json!([{"key": "api", "from": "1.0.0", "to": "1.1.0"}])
        );
    }
}
