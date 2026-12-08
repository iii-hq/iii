// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Swapping the binary, putting the old one back, and `exec`ing whichever is in place, once the
//! daemon has stopped its project and its engine.
//!
//! Two rules hold whatever stops the daemon. An unproven binary never stays: a stop before the
//! new engine verified its workers puts the old binary, file and lock back. And nothing starts
//! what the operator stopped: such a rollback is recorded as finished, or as one nobody restarts,
//! and neither the guard nor this process starts a daemon again.

use std::{
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use super::{
    Resume,
    record::{self, GuardLaunch, Loaded, Locked, Paths, Phase, Record},
    timeouts,
};
use crate::error::{ComposeError, Result};

/// The reason of a rollback the operator caused by stopping the daemon on trial.
pub(crate) const STOPPED_ON_TRIAL: &str =
    "the engine was stopped while the update was being checked";
/// The reason of an update stopped before the new binary ever ran.
pub(crate) const STOPPED_BEFORE_SWAP: &str =
    "the engine was stopped before the update restarted it";

/// What the daemon does once its serve loop stopped, instead of exiting. Each carries the record
/// as it was last written, which stands in for a record damaged on disk.
#[derive(Debug, Clone)]
pub(crate) enum RestartPlan {
    /// Install the new binary and start it.
    Swap { paths: Paths, record: Box<Record> },
    /// The old binary, file and lock are back: start the old binary.
    Rollback { paths: Paths, record: Box<Record> },
}

static PLAN: Mutex<Option<RestartPlan>> = Mutex::new(None);
static USER_STOP: AtomicBool = AtomicBool::new(false);
/// The update this process takes part in, while it may still roll back: a stop is written into
/// its record.
static WATCHED: Mutex<Option<(Paths, String)>> = Mutex::new(None);

pub(crate) fn request(plan: RestartPlan) {
    *PLAN.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(plan);
}

fn take_restart() -> Option<RestartPlan> {
    PLAN.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

/// The operator asked the daemon to stop: a signal, or `compose::stop`. An update in progress
/// then restarts nothing: this process does not, and the stop is marked beside its record at
/// once ([`record::mark_stop`]: no lock, no fsync), so neither the guard nor any later start does
/// if the process ends before it rolled back.
pub fn note_user_stop() {
    USER_STOP.store(true, Ordering::SeqCst);
    mark_watched();
}

/// A second signal ends the process now: the stop is marked first, as [`note_user_stop`] does.
/// A mark that cannot be written leaves an exit the guard takes for a crash.
pub fn note_forced_exit() {
    USER_STOP.store(true, Ordering::SeqCst);
    mark_watched();
}

/// From now on a stop of this process is written into the record of `paths` for `operation_id`.
pub(crate) fn watch(paths: &Paths, operation_id: &str) {
    *WATCHED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
        Some((paths.clone(), operation_id.to_string()));
}

/// The update ended, or never started: a stop is nobody's business but this process's.
pub(crate) fn unwatch() {
    *WATCHED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn watched() -> Option<(Paths, String)> {
    WATCHED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Marks a stop for the watched update, if one is.
fn mark_watched() {
    if let Some((paths, operation_id)) = watched() {
        record::mark_stop(&paths, &operation_id);
    }
}

/// Whether the operator stopped this process.
pub(crate) fn user_stopped() -> bool {
    USER_STOP.load(Ordering::SeqCst)
}

/// Why an update the operator stopped ended: before the new binary ever counted a start, or
/// while it was on trial.
pub(crate) fn stop_reason(record: &Record) -> &'static str {
    if record.phase == Phase::Restarting && record.attempts == 0 {
        STOPPED_BEFORE_SWAP
    } else {
        STOPPED_ON_TRIAL
    }
}

/// Called once the daemon stopped its project and its engine. A restart it was asked for
/// `exec`s and does not return, unless the operator stopped the daemon meanwhile. A new binary
/// still on trial puts the old one back: it `exec`s it when it failed to come up, and records
/// the update as rolled back without starting anything when it was stopped. Anything else ends
/// as `result` says.
pub(crate) fn after_serve(resume: Option<&Resume>, result: Result<()>) -> Result<()> {
    if let Some(plan) = take_restart() {
        return match plan {
            RestartPlan::Swap { paths, record } if user_stopped() => {
                stopped(&paths, &record, STOPPED_BEFORE_SWAP, result)
            }
            RestartPlan::Swap { paths, record } => swap_and_exec(&paths, &record, result),
            RestartPlan::Rollback { paths, record } if user_stopped() => {
                stopped(&paths, &record, STOPPED_ON_TRIAL, result)
            }
            RestartPlan::Rollback { paths, record } => Err(exec_recorded(&paths, &record)),
        };
    }
    match resume {
        Some(Resume::Trial { paths, record }) => after_trial(paths, record, result),
        Some(Resume::RolledBack { paths, record }) => {
            // The old engine stopped before it could finish the operation: the record does, so
            // `compose::operation` still answers for it after the next start.
            if user_stopped() {
                return stopped(paths, record, STOPPED_ON_TRIAL, result);
            }
            settled(super::trial::settle_rolled_back(paths, record), result)
        }
        _ => result,
    }
}

fn after_trial(paths: &Paths, record: &Record, result: Result<()>) -> Result<()> {
    let on_trial = match Locked::acquire(paths).and_then(|locked| locked.load()) {
        Ok(Loaded::Found(current)) => {
            current.operation_id == record.operation_id
                && matches!(current.phase, Phase::Restarting | Phase::Verifying)
        }
        // Unreadable: still on trial, as far as this process knows.
        Ok(Loaded::Damaged) | Err(_) => true,
        Ok(Loaded::Missing) => false,
    };
    if !on_trial {
        return result;
    }
    if user_stopped() {
        return stopped(paths, record, STOPPED_ON_TRIAL, result);
    }
    let reason = match &result {
        Err(error) => format!("iii could not start the project: {error}"),
        Ok(()) => "the daemon stopped before the workers were verified".to_string(),
    };
    crate::report::daemon_line(&format!("rolling back: {reason}"), true);
    Err(roll_back_and_exec(paths, record, &reason, false))
}

/// The operator stopped the daemon during the update: the old binary, file and lock go back,
/// the update ends as rolled back, and nothing starts. When it cannot end here, the record says
/// nobody restarts it, and the next start finishes it.
fn stopped(paths: &Paths, record: &Record, reason: &str, result: Result<()>) -> Result<()> {
    crate::report::daemon_line(&format!("engine update: rolling back: {reason}"), true);
    let rolled = Locked::acquire(paths).and_then(|locked| {
        let Some(mut current) = locked.read_or(record)? else {
            return Ok(());
        };
        if current.operation_id != record.operation_id || current.phase.finished() {
            return Ok(());
        }
        current.no_restart = true;
        roll_back_locked(&locked, &mut current, reason, false)
    });
    if let Err(error) = rolled {
        return settled(Err(error), result);
    }
    settled(super::trial::settle_rolled_back(paths, record), result)
}

/// `result`, unless the rollback could not be recorded as finished: that is reported, and
/// the exit says so.
fn settled(settle: Result<()>, result: Result<()>) -> Result<()> {
    match settle {
        Ok(()) => result,
        Err(error) => {
            crate::report::daemon_line(
                &format!("engine update: could not finish the rollback: {error}"),
                true,
            );
            result.and(Err(error))
        }
    }
}

/// Starts the guard, installs the new binary and `exec`s it. Returns only when it did not:
/// stopped meanwhile, or after it put back what it could.
fn swap_and_exec(paths: &Paths, fallback: &Record, result: Result<()>) -> Result<()> {
    let restart = timeouts().restart;
    let record = update_or(paths, fallback, |record| {
        record.restart_deadline = record::deadline(restart);
        record.claim();
        record.guard_pid = None;
    })?;
    // Never swap unless a guard that survives the daemon runs: nothing has changed yet.
    if let Err(error) = start_guard(paths, &record) {
        let reason = format!("the update's guard did not start: {error}");
        crate::report::daemon_line(&format!("engine update: {reason}"), true);
        return Err(roll_back_and_exec(paths, &record, &reason, false));
    }
    if user_stopped() {
        return stopped(paths, &record, STOPPED_BEFORE_SWAP, result);
    }
    if let Err(error) = install(&paths.new_binary(), &record.exe_path) {
        let reason = format!("could not replace {}: {error}", record.exe_path.display());
        return Err(roll_back_and_exec(paths, &record, &reason, false));
    }
    // A stop during the install: the old binary goes back, and nothing starts. The mask `exec`
    // sets blocks the stop signals on this thread only, so it does not cover the instant between
    // this check and `execv`: another thread can still take a stop there. Its handler marks the
    // stop beside the record first (`note_user_stop`, on the runtime's signal task), and the next
    // binary finds the mark when it starts and ends the update as stopped. A stop whose mark is
    // not written before `execv` replaces the process is lost: the new engine runs its trial, and
    // the next stop rolls it back. Only a stop that arrives once `execv` replaced the process
    // waits, under the mask the new image inherits, for the next binary's handlers.
    if user_stopped() {
        return stopped(paths, &record, STOPPED_BEFORE_SWAP, result);
    }
    let error = exec(&record);
    let reason = format!("could not start iii {}: {error}", record.to);
    Err(roll_back_and_exec(paths, &record, &reason, false))
}

/// Puts the old binary, file and lock back, records why, and `exec`s the old binary.
pub(crate) fn roll_back_and_exec(
    paths: &Paths,
    fallback: &Record,
    reason: &str,
    announced: bool,
) -> ComposeError {
    match roll_back(paths, fallback, reason, announced) {
        Ok(record) => exec_recorded(paths, &record),
        Err(error) => error,
    }
}

/// Puts the old binary, file and lock back and records why: the old engine finishes the
/// operation when it starts.
pub(crate) fn roll_back(
    paths: &Paths,
    fallback: &Record,
    reason: &str,
    announced: bool,
) -> Result<Record> {
    let locked = Locked::acquire(paths)?;
    let mut record = locked.read_or(fallback)?.ok_or_else(|| missing(paths))?;
    roll_back_locked(&locked, &mut record, reason, announced)?;
    Ok(record)
}

/// [`roll_back`], under a lock the caller already holds and with the record it read under it.
/// The phase is written first, then the files go back, each step safe to repeat: a crash
/// anywhere in between leaves a record that says to finish the rollback. The first reason
/// stays: a second rollback only repeats the first.
///
/// A binary already in place (the swap never happened, or a rollback repeated) is not copied
/// again. One that cannot be put back (a full disk) does not stop the rollback, which would fail
/// the same way on every start: the record says why, the file and lock still go back, and the
/// old engine runs from its saved copy ([`Paths::old_binary`]), kept until a start of the new
/// binary there puts it back ([`super::trial`]).
pub(crate) fn roll_back_locked(
    locked: &Locked,
    record: &mut Record,
    reason: &str,
    announced: bool,
) -> Result<()> {
    if record.phase != Phase::RollingBack {
        record.reason = Some(reason.to_string());
        record.rollback_announced = announced;
        record.phase = Phase::RollingBack;
    }
    locked.write(record)?;
    let old_binary = locked.paths().old_binary();
    if record::same_content(&old_binary, &record.exe_path) {
        if record.restore_failed.take().is_some() {
            locked.write(record)?;
        }
    } else if let Err(error) = install(&old_binary, &record.exe_path) {
        if !old_binary.is_file() {
            return Err(record::io(&record.exe_path)(error));
        }
        let why = unrestored(record, &old_binary, &error);
        crate::report::daemon_line(&format!("engine update: {why}"), true);
        record.restore_failed = Some(why);
        locked.write(record)?;
    } else if record.restore_failed.take().is_some() {
        locked.write(record)?;
    }
    restore_project(locked.paths(), record)
}

/// What the record says of an old binary that could not be put back at its path.
pub(crate) fn unrestored(record: &Record, old_binary: &Path, error: &std::io::Error) -> String {
    format!(
        "iii could not put its binary back at {} ({error}), so iii {} runs from its saved copy {}, \
         kept until iii {} is back there: every start of the new binary there puts it back first, \
         or runs the saved copy",
        record.exe_path.display(),
        record.from,
        old_binary.display(),
        record.from
    )
}

/// The binary a rollback starts: the one put back in place, or its saved copy when it could not
/// be put back.
pub(crate) fn rollback_binary(paths: &Paths, record: &Record) -> std::path::PathBuf {
    if record.restore_failed.is_some() && paths.old_binary().is_file() {
        paths.old_binary()
    } else {
        record.exe_path.clone()
    }
}

/// `exec`s the binary the record names, as the daemon was started: after a rollback whose binary
/// could not be put back, its saved copy.
pub(crate) fn exec_recorded(paths: &Paths, fallback: &Record) -> ComposeError {
    let mut record = match Locked::acquire(paths).and_then(|locked| locked.read_or(fallback)) {
        Ok(Some(record)) => record,
        Ok(None) => fallback.clone(),
        Err(error) => return error,
    };
    record.exe_path = rollback_binary(paths, &record);
    ComposeError::EngineUpdateFailed {
        reason: format!(
            "could not start {}: {}",
            record.exe_path.display(),
            exec(&record)
        ),
    }
}

/// Puts back the compose file and its lock saved before the update, with the permissions they
/// had; removes a lock the update created. A saved copy that is gone is passed over: the file
/// then stays as it is, and the daemon still starts.
pub(crate) fn restore_project(paths: &Paths, record: &Record) -> Result<()> {
    restore_file(&paths.old_compose(), &record.compose_file)?;
    if record.lock_existed {
        restore_file(&paths.old_lock(), &record.lock_file)?;
    } else {
        match std::fs::remove_file(&record.lock_file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(record::io(&record.lock_file)(error)),
        }
    }
    Ok(())
}

fn restore_file(saved: &Path, target: &Path) -> Result<()> {
    let bytes = match std::fs::read(saved) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::report::daemon_line(
                &format!(
                    "engine update: {} was not saved, so {} stays as it is",
                    saved.display(),
                    target.display()
                ),
                true,
            );
            return Ok(());
        }
        Err(error) => return Err(record::io(saved)(error)),
    };
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(saved)
            .ok()
            .map(|metadata| metadata.permissions().mode() & 0o7777)
    };
    #[cfg(not(unix))]
    let mode = None;
    record::write_atomically_with_mode(target, &bytes, mode)
}

/// Changes the record under its lock, and answers it as written.
pub(crate) fn update(paths: &Paths, change: impl FnOnce(&mut Record)) -> Result<Record> {
    let locked = Locked::acquire(paths)?;
    let mut record = locked.read()?.ok_or_else(|| missing(paths))?;
    change(&mut record);
    locked.write(&record)?;
    Ok(record)
}

/// [`update`], from `fallback` when the record on disk is damaged.
pub(crate) fn update_or(
    paths: &Paths,
    fallback: &Record,
    change: impl FnOnce(&mut Record),
) -> Result<Record> {
    let locked = Locked::acquire(paths)?;
    let mut record = locked.read_or(fallback)?.ok_or_else(|| missing(paths))?;
    change(&mut record);
    locked.write(&record)?;
    Ok(record)
}

fn missing(paths: &Paths) -> ComposeError {
    ComposeError::EngineUpdateFailed {
        reason: format!("{} disappeared", paths.record.display()),
    }
}

/// Copies `binary` beside `target`, executable and synced, then renames it over `target`: the
/// running process keeps the file it was started from, and `target` is the old file or the new
/// one at any moment.
pub(crate) fn install(binary: &Path, target: &Path) -> std::io::Result<()> {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let staged = dir.join(format!(".iii-engine-update-{}", std::process::id()));
    let installed = (|| {
        std::fs::copy(binary, &staged)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::File::open(&staged)?.sync_all()?;
        std::fs::rename(&staged, target)?;
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if installed.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    installed
}

/// The signals that stop a daemon.
#[cfg(unix)]
fn stop_signals() -> nix::sys::signal::SigSet {
    use nix::sys::signal::{SigSet, Signal};
    let mut signals = SigSet::empty();
    for signal in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
        signals.add(signal);
    }
    signals
}

/// Lets the stop signals in again. The `exec` of an update holds them back, so one that
/// arrives while the next binary starts waits for its handlers rather than killing it before
/// it can roll back: that binary calls this once its handlers are in place.
pub fn release_stop_signals() {
    #[cfg(unix)]
    {
        use nix::sys::signal::{SigmaskHow, pthread_sigmask};
        let _ = pthread_sigmask(SigmaskHow::SIG_UNBLOCK, Some(&stop_signals()), None);
    }
}

/// Replaces this process with `record`'s binary and command line. Returns only on failure.
pub(crate) fn exec(record: &Record) -> std::io::Error {
    use std::io::Write;

    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    #[cfg(unix)]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        use nix::sys::signal::{SigSet, SigmaskHow, pthread_sigmask};

        let text = |bytes: &[u8]| {
            CString::new(bytes).map_err(|_| std::io::Error::other("a NUL in the command line"))
        };
        let program = match text(record.exe_path.as_os_str().as_bytes()) {
            Ok(program) => program,
            Err(error) => return error,
        };
        let argv = match record
            .argv
            .iter()
            .map(|arg| text(arg.as_bytes()))
            .collect::<std::io::Result<Vec<_>>>()
        {
            Ok(argv) if !argv.is_empty() => argv,
            Ok(_) => vec![program.clone()],
            Err(error) => return error,
        };
        if let Err(error) = std::env::set_current_dir(&record.cwd) {
            return error;
        }
        // Not `Command::exec`: it would let every signal in again in the new image.
        let mut previous = SigSet::empty();
        let _ = pthread_sigmask(
            SigmaskHow::SIG_BLOCK,
            Some(&stop_signals()),
            Some(&mut previous),
        );
        let error = match nix::unistd::execv(&program, &argv) {
            Ok(never) => match never {},
            Err(errno) => std::io::Error::from(errno),
        };
        let _ = pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&previous), None);
        error
    }
    #[cfg(not(unix))]
    {
        let _ = record;
        std::io::Error::other("an engine update restarts only on unix")
    }
}

/// Starts the guard from the saved copy of the old binary, outside this process's session and
/// not as its child, then waits until it says, in the record, that it watches. It must outlive
/// this process: under a systemd service that would kill it with the daemon, it runs in a scope
/// of its own.
fn start_guard(paths: &Paths, record: &Record) -> std::io::Result<()> {
    let launch = record::Supervision::detect().guard;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.guard_log())?;
    // `sh` starts it in the background and exits at once, so it is nobody's child here.
    let mut shell = std::process::Command::new("/bin/sh");
    shell.arg("-c").arg("\"$0\" \"$@\" &");
    match launch {
        GuardLaunch::Direct => {
            shell.arg(paths.old_binary());
        }
        GuardLaunch::Scope { user } => {
            let systemd_run = record::which("systemd-run")
                .ok_or_else(|| std::io::Error::other("systemd-run is not installed"))?;
            shell.arg(systemd_run);
            if user {
                shell.arg("--user");
            }
            shell
                .arg("--scope")
                .arg("--quiet")
                .arg("--collect")
                .arg(format!(
                    "--unit=iii-engine-update-guard-{}-{}",
                    std::process::id(),
                    record::now_ms()
                ))
                .arg("--")
                .arg(paths.old_binary());
        }
        GuardLaunch::Impossible(reason) => return Err(std::io::Error::other(reason)),
    }
    shell
        .env(super::guard::ENV, &paths.record)
        .env_remove(crate::process::REAPER_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    let status = shell.status()?;
    if !status.success() {
        return Err(std::io::Error::other(format!("sh answered {status}")));
    }
    let deadline = Instant::now() + timeouts().guard_start;
    // Polls with a blocking sleep on purpose: by now the daemon has stopped its project and serves
    // nothing, so no operation waits for this thread.
    loop {
        let watching = Locked::acquire(paths)
            .and_then(|locked| locked.read())
            .ok()
            .flatten()
            .is_some_and(|current| {
                current.operation_id == record.operation_id && current.guard_pid.is_some()
            });
        if watching {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::other(format!(
                "it did not report within {}s; see {}",
                timeouts().guard_start.as_secs(),
                paths.guard_log().display()
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Unix only: Windows refuses every engine update before it touches a file.
    #[cfg(unix)]
    #[test]
    fn an_install_replaces_the_file_in_place_and_leaves_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("iii");
        let new = dir.path().join("new");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        let open = std::fs::File::open(&target).unwrap();
        install(&new, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        // The open file is still the old one, as the running binary is.
        let mut kept = String::new();
        std::io::Read::read_to_string(&mut &open, &mut kept).unwrap();
        assert_eq!(kept, "old");
        let names = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(names, ["iii", "new"].map(String::from).into());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    // Unix only: Windows refuses every engine update before it touches a file.
    #[cfg(unix)]
    #[test]
    fn a_rollback_puts_back_the_binary_the_file_and_the_lock_it_found() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(state.path());
        std::fs::create_dir_all(&paths.backup).unwrap();
        let exe = project.path().join("iii");
        let compose = project.path().join("worker-compose.yaml");
        let lock = project.path().join("worker-compose.lock");
        std::fs::write(paths.old_binary(), b"old binary").unwrap();
        std::fs::write(paths.old_compose(), b"old compose").unwrap();
        std::fs::write(&exe, b"new binary").unwrap();
        std::fs::write(&compose, b"new compose").unwrap();
        // The update created the lock: the rollback removes it.
        std::fs::write(&lock, b"new lock").unwrap();
        let mut written = super::super::record::tests::record();
        written.exe_path = exe.clone();
        written.compose_file = compose.clone();
        written.lock_file = lock.clone();
        written.lock_existed = false;
        Locked::acquire(&paths).unwrap().write(&written).unwrap();

        let record = roll_back(&paths, &written, "it broke", false).unwrap();
        assert_eq!(record.phase, Phase::RollingBack);
        assert_eq!(record.reason.as_deref(), Some("it broke"));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old binary");
        assert_eq!(std::fs::read(&compose).unwrap(), b"old compose");
        assert!(!lock.exists());

        // A second rollback keeps the first reason.
        let again = roll_back(&paths, &written, "something else", true).unwrap();
        assert_eq!(again.reason.as_deref(), Some("it broke"));
        assert!(!again.rollback_announced);
    }

    /// A stop writes `no_restart` into the update this process takes part in, and only while
    /// it may still roll back; a lock held too long leaves it unwritten (a crash, to the guard).
    #[test]
    fn a_binary_already_in_place_is_not_copied_again() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(state.path());
        std::fs::create_dir_all(&paths.backup).unwrap();
        let exe = project.path().join("iii");
        std::fs::write(paths.old_binary(), b"old binary").unwrap();
        // The swap never happened: the old bytes are still at the daemon's path, in a directory
        // nothing can be written to. Putting them back is not needed, so it cannot fail.
        std::fs::write(&exe, b"old binary").unwrap();
        let mut written = super::super::record::tests::record();
        written.exe_path = exe.clone();
        written.compose_file = project.path().join("worker-compose.yaml");
        written.lock_file = project.path().join("worker-compose.lock");
        written.restore_failed = Some("an earlier try".into());
        Locked::acquire(&paths).unwrap().write(&written).unwrap();
        #[cfg(unix)]
        let read_only = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(project.path(), std::fs::Permissions::from_mode(0o555))
                .unwrap();
            // Root writes anyway: the copy would then succeed, and prove nothing.
            std::fs::write(project.path().join("probe"), b"").is_err()
        };
        #[cfg(not(unix))]
        let read_only = true;

        let record = roll_back(&paths, &written, "stopped", false).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(project.path(), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        if read_only {
            assert_eq!(record.restore_failed, None, "the old bytes are in place");
            assert_eq!(rollback_binary(&paths, &record), exe);
        }
        assert_eq!(std::fs::read(&exe).unwrap(), b"old binary");
    }
}
