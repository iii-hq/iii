// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The guard: a small process the old daemon starts from its saved binary just before it
//! `exec`s the new one. It rolls back what the new binary cannot roll back itself: a binary that
//! dies before it reads the record, or one that hangs.
//!
//! It leads a session of its own, so the end of the daemon's process group (a terminal that
//! closes, launchd cleaning up a job) does not end it. Under systemd it lives only as long as the
//! unit's control group does: with `KillMode=process` it outlives a crash of the daemon, with the
//! default `control-group` it dies with it, and the trial counter alone rolls a crash loop back.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use super::{
    RESTART_TIMEOUT,
    record::{Locked, Paths, Phase, Record, Supervisor, now_secs},
    restart,
};

/// Present in the environment of the process that should run [`run`], naming the record.
pub const ENV: &str = "III_COMPOSE_ENGINE_UPDATE_GUARD";

const POLL: Duration = Duration::from_secs(2);
/// Long past any update's own deadlines.
const LIFETIME: Duration = Duration::from_secs(20 * 60);
/// How long a supervised daemon may stay dead before the guard rolls back: longer than
/// systemd's `RestartSec` and launchd's throttle.
const SUPERVISED_GRACE: u64 = 30;
/// How long a supervised daemon may stay dead after a rollback before the guard starts it.
const SUPERVISED_START: u64 = 60;
/// How far past the verification deadline the guard waits for the daemon to decide.
const VERIFY_SLACK: u64 = 30;

/// The record this process was started to guard, if it was started as the guard.
pub fn requested() -> Option<PathBuf> {
    std::env::var_os(ENV)
        .filter(|record| !record.is_empty())
        .map(PathBuf::from)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    Wait,
    Exit,
    /// Put the old binary, file and lock back; stop the daemon first when it hangs.
    RollBack {
        reason: String,
        kill: bool,
    },
    /// Start the old daemon: nothing else will.
    Start,
}

/// What the guard saw on one poll.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Seen {
    pub now: u64,
    pub started: u64,
    pub alive: bool,
    /// Seconds since the daemon was first seen dead.
    pub dead_for: Option<u64>,
}

pub(crate) fn decide(record: Option<&Record>, operation_id: &str, seen: Seen) -> Action {
    let Some(record) = record.filter(|record| record.operation_id == operation_id) else {
        return Action::Exit;
    };
    if record.phase.finished() || seen.now.saturating_sub(seen.started) > LIFETIME.as_secs() {
        return Action::Exit;
    }
    let supervised = record.supervisor != Supervisor::None;
    let dead_for = |seconds: u64| !seen.alive && seen.dead_for.is_some_and(|dead| dead >= seconds);
    match record.phase {
        Phase::Restarting if seen.now > record.restart_deadline => Action::RollBack {
            reason: format!(
                "iii {} did not start within {}s",
                record.to,
                RESTART_TIMEOUT.as_secs()
            ),
            kill: seen.alive,
        },
        Phase::Verifying
            if record
                .verify_deadline
                .is_some_and(|deadline| seen.now > deadline + VERIFY_SLACK) =>
        {
            Action::RollBack {
                reason: format!("iii {} did not verify its workers in time", record.to),
                kill: seen.alive,
            }
        }
        Phase::Restarting | Phase::Verifying
            if dead_for(if supervised { SUPERVISED_GRACE } else { 0 }) =>
        {
            Action::RollBack {
                reason: format!("iii {} stopped before its workers were verified", record.to),
                kill: false,
            }
        }
        Phase::RollingBack if dead_for(if supervised { SUPERVISED_START } else { 0 }) => {
            Action::Start
        }
        _ => Action::Wait,
    }
}

/// Watches `record` until its update ends. The exit code of the guard process.
pub fn run(record: &Path) -> i32 {
    #[cfg(unix)]
    let _ = nix::unistd::setsid();
    let paths = Paths::of_record(record);
    let Some(first) = Locked::existing(&paths)
        .ok()
        .flatten()
        .and_then(|locked| locked.read().ok().flatten())
    else {
        log("no engine update to guard");
        return 0;
    };
    let operation_id = first.operation_id;
    log(&format!(
        "guarding the update of iii {} to {} (pid {})",
        first.from, first.to, first.pid
    ));
    let started = now_secs();
    let mut dead_since = None;
    loop {
        std::thread::sleep(POLL);
        let locked = match Locked::existing(&paths) {
            Ok(Some(locked)) => locked,
            // The project's state went with it: nothing is left to guard.
            Ok(None) => {
                log("the record is gone");
                return 0;
            }
            Err(error) => {
                log(&format!("cannot lock the record: {error}"));
                if now_secs().saturating_sub(started) > LIFETIME.as_secs() {
                    return 1;
                }
                continue;
            }
        };
        let mut record = locked.read().ok().flatten();
        let now = now_secs();
        let alive = record.as_ref().is_some_and(|record| alive(record.pid));
        dead_since = if alive {
            None
        } else {
            dead_since.or(Some(now))
        };
        let seen = Seen {
            now,
            started,
            alive,
            dead_for: dead_since.map(|since| now.saturating_sub(since)),
        };
        match (
            decide(record.as_ref(), &operation_id, seen),
            record.as_mut(),
        ) {
            (Action::Wait, _) => {}
            (Action::RollBack { reason, kill }, Some(record)) => {
                log(&format!("rolling back: {reason}"));
                if let Err(error) = restart::roll_back_locked(&locked, record, &reason, false) {
                    log(&format!("could not roll back: {error}"));
                    return 1;
                }
                // After the old binary is back, so a supervisor that restarts it starts that.
                if kill {
                    stop(record.pid);
                }
            }
            (Action::Start, Some(record)) => {
                drop(locked);
                match start(record) {
                    Ok(pid) => log(&format!("started iii {} again (pid {pid})", record.from)),
                    Err(error) => log(&format!("could not start iii {}: {error}", record.from)),
                }
                return 0;
            }
            _ => {
                log("the update ended");
                return 0;
            }
        }
    }
}

fn log(message: &str) {
    eprintln!("[engine-update-guard {}] {message}", now_secs());
}

/// Whether `pid` runs: a zombie waiting for its parent does not.
fn alive(pid: u32) -> bool {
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
        let _ = pid;
        false
    }
}

/// Stops a daemon that hangs. Its reaper stops its workers and its engine when it dies.
fn stop(pid: u32) {
    #[cfg(unix)]
    {
        use nix::{sys::signal, unistd::Pid};
        let _ = signal::kill(Pid::from_raw(pid as i32), signal::Signal::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Starts the old daemon as it was started, writing where it wrote.
fn start(record: &Record) -> std::io::Result<u32> {
    use std::process::{Command, Stdio};

    let output = |path: &Option<PathBuf>| {
        path.as_ref()
            .and_then(|path| std::fs::OpenOptions::new().append(true).open(path).ok())
            .map_or_else(Stdio::inherit, Stdio::from)
    };
    let mut argv = record.argv.iter();
    let mut command = Command::new(&record.exe_path);
    #[cfg(unix)]
    if let Some(arg0) = argv.next() {
        use std::os::unix::process::CommandExt;
        command.arg0(arg0);
    }
    #[cfg(not(unix))]
    let _ = argv.next();
    command
        .args(argv)
        .current_dir(&record.cwd)
        .env_remove(ENV)
        .env_remove(crate::process::REAPER_ENV)
        .stdin(Stdio::null())
        .stdout(output(&record.stdout))
        .stderr(output(&record.stderr));
    command.spawn().map(|child| child.id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_update::record::tests::record;

    const NOW: u64 = 1_000_000;

    fn at(phase: Phase, supervisor: Supervisor) -> Record {
        let mut record = record();
        record.phase = phase;
        record.supervisor = supervisor;
        record.restart_deadline = NOW + 60;
        record
    }

    fn seen(alive: bool, dead_for: Option<u64>) -> Seen {
        Seen {
            now: NOW,
            started: NOW - 10,
            alive,
            dead_for,
        }
    }

    #[test]
    fn a_new_binary_that_dies_unsupervised_is_rolled_back_and_the_old_one_started() {
        let restarting = at(Phase::Restarting, Supervisor::None);
        assert_eq!(
            decide(Some(&restarting), "op", seen(true, None)),
            Action::Wait
        );
        assert!(matches!(
            decide(Some(&restarting), "op", seen(false, Some(0))),
            Action::RollBack { kill: false, reason } if reason.contains("stopped before")
        ));
        let rolling = at(Phase::RollingBack, Supervisor::None);
        assert_eq!(
            decide(Some(&rolling), "op", seen(false, Some(2))),
            Action::Start
        );
        assert_eq!(decide(Some(&rolling), "op", seen(true, None)), Action::Wait);
    }

    #[test]
    fn a_supervisor_gets_time_to_restart_the_daemon_first() {
        let restarting = at(Phase::Restarting, Supervisor::Systemd);
        assert_eq!(
            decide(Some(&restarting), "op", seen(false, Some(5))),
            Action::Wait
        );
        assert!(matches!(
            decide(Some(&restarting), "op", seen(false, Some(SUPERVISED_GRACE))),
            Action::RollBack { .. }
        ));
        let rolling = at(Phase::RollingBack, Supervisor::Launchd);
        assert_eq!(
            decide(Some(&rolling), "op", seen(false, Some(SUPERVISED_GRACE))),
            Action::Wait
        );
        assert_eq!(
            decide(Some(&rolling), "op", seen(false, Some(SUPERVISED_START))),
            Action::Start
        );
    }

    #[test]
    fn a_daemon_that_hangs_past_its_deadlines_is_stopped() {
        let restarting = at(Phase::Restarting, Supervisor::Systemd);
        let late = Seen {
            now: NOW + 61,
            ..seen(true, None)
        };
        assert!(matches!(
            decide(Some(&restarting), "op", late),
            Action::RollBack { kill: true, .. }
        ));
        let mut verifying = at(Phase::Verifying, Supervisor::None);
        verifying.verify_deadline = Some(NOW);
        assert_eq!(
            decide(Some(&verifying), "op", seen(true, None)),
            Action::Wait
        );
        let past = Seen {
            now: NOW + VERIFY_SLACK + 1,
            ..seen(true, None)
        };
        assert!(matches!(
            decide(Some(&verifying), "op", past),
            Action::RollBack { kill: true, .. }
        ));
    }

    #[test]
    fn the_guard_leaves_once_the_update_ended_or_is_another_one() {
        let done = at(Phase::Complete, Supervisor::None);
        assert_eq!(decide(Some(&done), "op", seen(true, None)), Action::Exit);
        let failed = at(Phase::Failed, Supervisor::None);
        assert_eq!(
            decide(Some(&failed), "op", seen(false, Some(99))),
            Action::Exit
        );
        let other = at(Phase::Restarting, Supervisor::None);
        assert_eq!(
            decide(Some(&other), "another", seen(false, Some(9))),
            Action::Exit
        );
        assert_eq!(decide(None, "op", seen(false, Some(9))), Action::Exit);
        let old = Seen {
            now: NOW + LIFETIME.as_secs(),
            ..seen(true, None)
        };
        assert_eq!(decide(Some(&other), "op", old), Action::Exit);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_zombie_is_not_alive() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !alive(pid),
            "an exited child not yet waited for is a zombie"
        );
        child.wait().unwrap();
        assert!(alive(std::process::id()));
    }
}
