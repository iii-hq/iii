// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Swapping the binary, putting the old one back, and `exec`ing whichever is in place, once the
//! daemon has stopped its project and its engine.

use std::{path::Path, sync::Mutex};

use super::{
    RESTART_TIMEOUT, Resume,
    record::{self, Locked, Paths, Phase, Record},
};
use crate::error::{ComposeError, Result};

/// What the daemon does once its serve loop stopped, instead of exiting.
#[derive(Debug, Clone)]
pub(crate) enum RestartPlan {
    /// Install the new binary and start it.
    Swap { paths: Paths },
    /// The old binary, file and lock are back: start the old binary.
    Rollback { paths: Paths },
}

static PLAN: Mutex<Option<RestartPlan>> = Mutex::new(None);

pub(crate) fn request(plan: RestartPlan) {
    *PLAN.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(plan);
}

fn take_restart() -> Option<RestartPlan> {
    PLAN.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

/// Called once the daemon stopped its project and its engine. A restart it was asked for
/// `exec`s and does not return. A new binary still on trial puts the old one back: it `exec`s it
/// when it failed to come up, and records the update as rolled back when it was stopped. Anything
/// else ends as `result` says.
pub(crate) fn after_serve(resume: Option<&Resume>, result: Result<()>) -> Result<()> {
    if let Some(plan) = take_restart() {
        return Err(match plan {
            RestartPlan::Swap { paths } => swap_and_exec(&paths),
            RestartPlan::Rollback { paths } => exec_recorded(&paths),
        });
    }
    match resume {
        Some(Resume::Trial { paths, record }) => after_trial(paths, &record.operation_id, result),
        Some(Resume::RolledBack { paths, record }) => {
            // The old engine stopped before it could finish the operation: the record does, so
            // `compose::operation` still answers for it after the next start.
            let _ = super::trial::settle_rolled_back(paths, &record.operation_id);
            result
        }
        _ => result,
    }
}

fn after_trial(paths: &Paths, operation_id: &str, result: Result<()>) -> Result<()> {
    let on_trial = Locked::acquire(paths)
        .and_then(|locked| locked.read())
        .ok()
        .flatten()
        .is_some_and(|record| {
            record.operation_id == operation_id
                && matches!(record.phase, Phase::Restarting | Phase::Verifying)
        });
    if !on_trial {
        return result;
    }
    match &result {
        Err(error) => {
            let reason = format!("iii could not start the project: {error}");
            crate::report::daemon_line(&format!("rolling back: {reason}"), true);
            Err(roll_back_and_exec(paths, &reason, false))
        }
        // Stopped while it verified: the old binary, file and lock go back, and the update
        // ends as rolled back without starting anything the operator just stopped.
        Ok(()) => {
            let reason = "the daemon was stopped before the workers were verified";
            if let Err(error) = roll_back(paths, reason, false) {
                crate::report::daemon_line(&format!("engine update: {error}"), true);
                return result;
            }
            let _ = super::trial::settle_rolled_back(paths, operation_id);
            result
        }
    }
}

/// Installs the new binary and `exec`s it. Returns only when that failed, after it put back
/// what it could.
fn swap_and_exec(paths: &Paths) -> ComposeError {
    let record = match update(paths, |record| {
        record.restart_deadline = record::deadline(RESTART_TIMEOUT);
        record.pid = std::process::id();
    }) {
        Ok(record) => record,
        Err(error) => return error,
    };
    if let Err(error) = install(&paths.new_binary(), &record.exe_path) {
        let reason = format!("could not replace {}: {error}", record.exe_path.display());
        return roll_back_and_exec(paths, &reason, false);
    }
    if let Err(error) = spawn_guard(paths) {
        crate::report::daemon_line(&format!("engine update: no guard: {error}"), true);
    }
    let error = exec(&record);
    let reason = format!("could not start iii {}: {error}", record.to);
    roll_back_and_exec(paths, &reason, false)
}

/// Puts the old binary, file and lock back, records why, and `exec`s the old binary.
pub(crate) fn roll_back_and_exec(paths: &Paths, reason: &str, announced: bool) -> ComposeError {
    if let Err(error) = roll_back(paths, reason, announced) {
        return error;
    }
    exec_recorded(paths)
}

/// Puts the old binary, file and lock back and records why: the old engine finishes the
/// operation when it starts.
pub(crate) fn roll_back(paths: &Paths, reason: &str, announced: bool) -> Result<Record> {
    let locked = Locked::acquire(paths)?;
    let mut record = locked.read()?.ok_or_else(|| missing(paths))?;
    roll_back_locked(&locked, &mut record, reason, announced)?;
    Ok(record)
}

/// [`roll_back`], under a lock the caller already holds and with the record it read under it.
/// The first reason stays: a second rollback only repeats the first.
pub(crate) fn roll_back_locked(
    locked: &Locked,
    record: &mut Record,
    reason: &str,
    announced: bool,
) -> Result<()> {
    restore_binary(locked.paths(), record)?;
    restore_project(locked.paths(), record)?;
    if record.phase != Phase::RollingBack {
        record.reason = Some(reason.to_string());
        record.rollback_announced = announced;
    }
    record.phase = Phase::RollingBack;
    locked.write(record)
}

/// `exec`s the binary the record names, as the daemon was started.
pub(crate) fn exec_recorded(paths: &Paths) -> ComposeError {
    let record = match Locked::acquire(paths).and_then(|locked| locked.read()) {
        Ok(Some(record)) => record,
        Ok(None) => return missing(paths),
        Err(error) => return error,
    };
    ComposeError::EngineUpdateFailed {
        reason: format!(
            "could not start {}: {}",
            record.exe_path.display(),
            exec(&record)
        ),
    }
}

/// Puts back the binary saved before the update.
pub(crate) fn restore_binary(paths: &Paths, record: &Record) -> Result<()> {
    install(&paths.old_binary(), &record.exe_path).map_err(record::io(&record.exe_path))
}

/// Puts back the compose file and its lock saved before the update; removes a lock the update
/// created.
pub(crate) fn restore_project(paths: &Paths, record: &Record) -> Result<()> {
    let compose = std::fs::read(paths.old_compose()).map_err(record::io(&paths.old_compose()))?;
    record::write_atomically(&record.compose_file, &compose)?;
    if record.lock_existed {
        let lock = std::fs::read(paths.old_lock()).map_err(record::io(&paths.old_lock()))?;
        record::write_atomically(&record.lock_file, &lock)?;
    } else {
        match std::fs::remove_file(&record.lock_file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(record::io(&record.lock_file)(error)),
        }
    }
    Ok(())
}

/// Changes the record under its lock, and answers it as written.
pub(crate) fn update(paths: &Paths, change: impl FnOnce(&mut Record)) -> Result<Record> {
    let locked = Locked::acquire(paths)?;
    let mut record = locked.read()?.ok_or_else(|| missing(paths))?;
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
        std::fs::rename(&staged, target)
    })();
    if installed.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    installed
}

/// Replaces this process with `record`'s binary and command line. Returns only on failure.
pub(crate) fn exec(record: &Record) -> std::io::Error {
    use std::io::Write;

    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        let mut argv = record.argv.iter();
        let mut command = std::process::Command::new(&record.exe_path);
        if let Some(arg0) = argv.next() {
            command.arg0(arg0);
        }
        command.args(argv).current_dir(&record.cwd).exec()
    }
    #[cfg(not(unix))]
    {
        let _ = record;
        std::io::Error::other("an engine update restarts only on unix")
    }
}

/// Starts the guard from the saved copy of the old binary, outside this process's session and
/// not as its child: it must outlive this process, and never wait as its zombie.
fn spawn_guard(paths: &Paths) -> std::io::Result<()> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.guard_log())?;
    // `sh` starts it in the background and exits at once, so it is nobody's child here.
    let mut shell = std::process::Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg("\"$0\" &")
        .arg(paths.old_binary())
        .env(super::guard::ENV, &paths.record)
        .env_remove(crate::process::REAPER_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    let status = shell.status()?;
    if !status.success() {
        return Err(std::io::Error::other(format!("sh answered {status}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let record = roll_back(&paths, "it broke", false).unwrap();
        assert_eq!(record.phase, Phase::RollingBack);
        assert_eq!(record.reason.as_deref(), Some("it broke"));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old binary");
        assert_eq!(std::fs::read(&compose).unwrap(), b"old compose");
        assert!(!lock.exists());

        // A second rollback keeps the first reason.
        let again = roll_back(&paths, "something else", true).unwrap();
        assert_eq!(again.reason.as_deref(), Some("it broke"));
        assert!(!again.rollback_announced);
    }
}
