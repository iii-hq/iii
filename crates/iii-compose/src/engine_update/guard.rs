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
    time::{Duration, Instant},
};

use super::{
    record::{self, Held, Loaded, Locked, Paths, Phase, Record, Supervisor, now_secs},
    restart, timeouts,
};

/// Present in the environment of the process that should run [`run`], naming the record.
pub const ENV: &str = "III_COMPOSE_ENGINE_UPDATE_GUARD";

/// Long past any update's own deadlines: a restart (90 s), an up (15 min), a verification
/// (2 min) and a supervisor's start (1 min) come to under 20 minutes.
const LIFETIME: Duration = Duration::from_secs(30 * 60);

/// The record this process was started to guard, if it was started as the guard.
pub fn requested() -> Option<PathBuf> {
    std::env::var_os(ENV)
        .filter(|record| !record.is_empty())
        .map(PathBuf::from)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    Wait,
    Exit(String),
    /// Put the old binary, file and lock back; stop the daemon first when it hangs.
    RollBack {
        reason: String,
        kill: bool,
    },
    /// Start the old daemon: nothing else will.
    Start,
}

/// What the guard saw on one poll, each deadline already measured on its own clock.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Seen {
    pub alive: bool,
    /// How long the daemon has been seen dead.
    pub dead_for: Option<Duration>,
    pub restart_expired: bool,
    /// Past the verification's deadline and the slack after it.
    pub verify_expired: bool,
    pub up_expired: bool,
    /// No heartbeat for longer than the stall timeout while the project starts.
    pub stalled: bool,
    pub lifetime_over: bool,
}

pub(crate) fn decide(record: Option<&Record>, operation_id: &str, seen: Seen) -> Action {
    let Some(record) = record else {
        return Action::Exit("the record is gone".to_string());
    };
    if record.operation_id != operation_id {
        return Action::Exit(format!(
            "another update ({}) took over",
            record.operation_id
        ));
    }
    if record.phase.finished() {
        return Action::Exit("the update ended".to_string());
    }
    if seen.lifetime_over {
        return Action::Exit("past its lifetime".to_string());
    }
    let limits = timeouts();
    let supervised = record.supervisor != Supervisor::None;
    let dead_for =
        |length: Duration| !seen.alive && seen.dead_for.is_some_and(|dead| dead >= length);
    let grace = if supervised {
        limits.supervised_grace
    } else {
        Duration::ZERO
    };
    let to = &record.to;
    match record.phase {
        Phase::Restarting if seen.restart_expired => Action::RollBack {
            reason: format!(
                "iii {to} did not start within {}s",
                limits.restart.as_secs()
            ),
            kill: seen.alive,
        },
        Phase::Verifying if seen.verify_expired => Action::RollBack {
            reason: format!("iii {to} did not verify its workers in time"),
            kill: seen.alive,
        },
        Phase::Verifying if seen.up_expired => Action::RollBack {
            reason: format!(
                "iii {to} did not bring the project up within {}s",
                limits.up.as_secs()
            ),
            kill: seen.alive,
        },
        Phase::Verifying if seen.stalled && seen.alive => Action::RollBack {
            reason: format!("iii {to} stopped responding while its project started"),
            kill: true,
        },
        Phase::Restarting | Phase::Verifying if dead_for(grace) => Action::RollBack {
            reason: format!("iii {to} stopped before its workers were verified"),
            kill: false,
        },
        Phase::RollingBack if record.no_restart && !seen.alive => Action::Exit(
            "the daemon was stopped by its operator: nothing starts it again".to_string(),
        ),
        Phase::RollingBack
            if dead_for(if supervised {
                limits.supervised_start
            } else {
                Duration::ZERO
            }) =>
        {
            Action::Start
        }
        _ => Action::Wait,
    }
}

/// A deadline from the record, measured on this process's monotonic clock from the moment it
/// was first seen: a wall clock that jumps afterwards moves it neither way, and one set back
/// before it was seen gives it no more than its length.
#[derive(Debug, Default)]
struct Anchor {
    value: Option<u64>,
    at: Option<Instant>,
}

impl Anchor {
    fn expired(&mut self, value: Option<u64>, length: Duration, after: Duration) -> bool {
        if value != self.value {
            self.value = value;
            let now = now_secs();
            self.at = value.map(|deadline| {
                let left = deadline.saturating_sub(now).min(length.as_secs());
                Instant::now() + Duration::from_secs(left) + after
            });
        }
        self.at.is_some_and(|at| Instant::now() >= at)
    }
}

/// The new daemon's heartbeat, and since when it has not changed.
#[derive(Debug)]
struct Beat {
    value: Option<u64>,
    since: Instant,
}

impl Beat {
    fn stalled(&mut self, value: Option<u64>, stall: Duration) -> bool {
        if value != self.value {
            self.value = value;
            self.since = Instant::now();
        }
        self.value.is_some() && self.since.elapsed() >= stall
    }
}

/// Watches `record` until its update ends. The exit code of the guard process.
pub fn run(record: &Path) -> i32 {
    #[cfg(unix)]
    let _ = nix::unistd::setsid();
    let paths = match guarded_paths(record) {
        Ok(paths) => paths,
        Err(refused) => {
            log(&refused);
            return 2;
        }
    };
    let limits = timeouts();
    // The last record read whole: it stands in for one damaged on disk, so the guard still
    // rolls back what it knows of.
    let mut known = {
        let Some(locked) = Locked::existing(&paths).ok().flatten() else {
            log("no engine update to guard");
            return 0;
        };
        let Ok(Some(mut first)) = locked.read() else {
            log("no engine update to guard");
            return 0;
        };
        if paths_of(&first).record != paths.record {
            log(&format!(
                "{} belongs to another project ({}); not guarding it",
                paths.record.display(),
                first.compose_file.display()
            ));
            return 2;
        }
        first.guard_pid = Some(std::process::id());
        if let Err(error) = locked.write(&first) {
            log(&format!("cannot write the record: {error}"));
            return 1;
        }
        first
    };
    let operation_id = known.operation_id.clone();
    log(&format!(
        "guarding the update of iii {} to {} (pid {})",
        known.from, known.to, known.pid
    ));
    let started = Instant::now();
    let mut dead_since: Option<Instant> = None;
    let (mut restart_at, mut verify_at, mut up_at) =
        (Anchor::default(), Anchor::default(), Anchor::default());
    let mut beat = Beat {
        value: None,
        since: Instant::now(),
    };
    loop {
        std::thread::sleep(limits.guard_poll);
        // Never waits for the lock: a daemon that hangs while it holds it would hold the guard
        // too. While it is held, the guard reads without it, and only stops a daemon that hangs.
        let locked = match Locked::try_existing(&paths) {
            Ok(Some(Held::Locked(locked))) => Some(locked),
            Ok(Some(Held::Busy)) => None,
            // The project's state went with it: nothing is left to guard.
            Ok(None) => {
                log("the record is gone");
                return 0;
            }
            Err(error) => {
                log(&format!("cannot lock the record: {error}"));
                if started.elapsed() > LIFETIME {
                    return 1;
                }
                continue;
            }
        };
        let loaded = match &locked {
            Some(locked) => locked.load(),
            None => record::load_unlocked(&paths),
        };
        let mut record = match loaded {
            Ok(Loaded::Found(record)) => {
                known = (*record).clone();
                Some(*record)
            }
            Ok(Loaded::Damaged) => {
                log("the record is damaged; going on from the last copy read");
                Some(known.clone())
            }
            Ok(Loaded::Missing) => None,
            Err(error) => {
                log(&format!("cannot read the record: {error}"));
                continue;
            }
        };
        let alive = record.as_ref().is_some_and(Record::daemon_alive);
        dead_since = if alive {
            None
        } else {
            dead_since.or(Some(Instant::now()))
        };
        let seen = match &record {
            Some(current) => {
                let starting =
                    current.phase == Phase::Verifying && current.verify_deadline.is_none();
                Seen {
                    alive,
                    dead_for: dead_since.map(|since| since.elapsed()),
                    restart_expired: current.phase == Phase::Restarting
                        && restart_at.expired(
                            Some(current.restart_deadline),
                            limits.restart,
                            Duration::ZERO,
                        ),
                    verify_expired: verify_at.expired(
                        current.verify_deadline,
                        limits.verify,
                        limits.verify_slack,
                    ),
                    up_expired: starting
                        && up_at.expired(current.up_deadline, limits.up, Duration::ZERO),
                    stalled: starting && beat.stalled(current.heartbeat, limits.stall),
                    lifetime_over: started.elapsed() > LIFETIME,
                }
            }
            None => Seen::default(),
        };
        let action = decide(record.as_ref(), &operation_id, seen);
        let Some(locked) = locked else {
            // Somebody holds the record. A daemon past its deadline that holds it is stopped,
            // which lets it go; the rollback follows once the guard has it.
            match (&action, &record) {
                (Action::RollBack { reason, kill: true }, Some(record)) => {
                    log(&format!(
                        "stopping pid {}, which holds the record: {reason}",
                        record.pid
                    ));
                    stop(record);
                }
                (Action::Exit(why), _) => {
                    log(&format!("leaving: {why}"));
                    return 0;
                }
                _ => {}
            }
            continue;
        };
        match (action, record.as_mut()) {
            (Action::Wait, _) => {}
            (Action::RollBack { reason, kill }, Some(record)) => {
                log(&format!("rolling back: {reason}"));
                if let Err(error) = restart::roll_back_locked(&locked, record, &reason, false) {
                    log(&format!("could not roll back: {error}"));
                    return 1;
                }
                known = record.clone();
                // After the old binary is back, so a supervisor that restarts it starts that.
                if kill {
                    stop(record);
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
            (Action::Exit(why), _) => {
                log(&format!("leaving: {why}"));
                return 0;
            }
            (_, None) => {
                log("leaving: the record is gone");
                return 0;
            }
        }
    }
}

/// The paths of the update `record` names, refusing anything but a compose state record: the
/// guard writes files and signals processes on what that file says.
fn guarded_paths(record: &Path) -> Result<Paths, String> {
    if !record.is_absolute()
        || record.file_name() != Some(std::ffi::OsStr::new("engine-update.json"))
    {
        return Err(format!(
            "{} is not an engine update record; not guarding it",
            record.display()
        ));
    }
    Ok(Paths::of_record(record))
}

/// Where the project of `record` keeps its update, as a daemon of it would name it.
fn paths_of(record: &Record) -> Paths {
    Paths::for_project(&record.compose_file)
}

fn log(message: &str) {
    eprintln!("[engine-update-guard {}] {message}", now_secs());
}

/// Stops a daemon that hangs, only when the pid is still the process the record names. Its
/// reaper stops its workers and its engine when it dies.
fn stop(record: &Record) {
    if !record::same_process(record.pid, record.pid_birth.as_ref()) {
        log(&format!(
            "not stopping pid {}: it is not the daemon the record names any more",
            record.pid
        ));
        return;
    }
    #[cfg(unix)]
    {
        use nix::{sys::signal, unistd::Pid};
        let _ = signal::kill(Pid::from_raw(record.pid as i32), signal::Signal::SIGKILL);
    }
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

    fn at(phase: Phase, supervisor: Supervisor) -> Record {
        let mut record = record();
        record.phase = phase;
        record.supervisor = supervisor;
        record
    }

    fn seen(alive: bool, dead_for: Option<u64>) -> Seen {
        Seen {
            alive,
            dead_for: dead_for.map(Duration::from_secs),
            ..Seen::default()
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
    fn nothing_starts_a_daemon_its_operator_stopped() {
        let mut stopped = at(Phase::RollingBack, Supervisor::None);
        stopped.no_restart = true;
        assert!(matches!(
            decide(Some(&stopped), "op", seen(false, Some(600))),
            Action::Exit(why) if why.contains("operator")
        ));
        stopped.supervisor = Supervisor::Systemd;
        assert!(matches!(
            decide(Some(&stopped), "op", seen(false, Some(600))),
            Action::Exit(_)
        ));
    }

    #[test]
    fn a_supervisor_gets_time_to_restart_the_daemon_first() {
        let limits = timeouts();
        let restarting = at(Phase::Restarting, Supervisor::Systemd);
        assert_eq!(
            decide(Some(&restarting), "op", seen(false, Some(1))),
            Action::Wait
        );
        assert!(matches!(
            decide(
                Some(&restarting),
                "op",
                seen(false, Some(limits.supervised_grace.as_secs()))
            ),
            Action::RollBack { .. }
        ));
        let rolling = at(Phase::RollingBack, Supervisor::Launchd);
        assert_eq!(
            decide(
                Some(&rolling),
                "op",
                seen(false, Some(limits.supervised_grace.as_secs()))
            ),
            Action::Wait
        );
        assert_eq!(
            decide(
                Some(&rolling),
                "op",
                seen(false, Some(limits.supervised_start.as_secs()))
            ),
            Action::Start
        );
    }

    #[test]
    fn a_daemon_that_hangs_past_its_deadlines_is_stopped() {
        let restarting = at(Phase::Restarting, Supervisor::Systemd);
        let late = Seen {
            restart_expired: true,
            ..seen(true, None)
        };
        assert!(matches!(
            decide(Some(&restarting), "op", late),
            Action::RollBack { kill: true, .. }
        ));
        let verifying = at(Phase::Verifying, Supervisor::None);
        assert_eq!(
            decide(Some(&verifying), "op", seen(true, None)),
            Action::Wait
        );
        for seen in [
            Seen {
                verify_expired: true,
                ..seen(true, None)
            },
            Seen {
                up_expired: true,
                ..seen(true, None)
            },
            Seen {
                stalled: true,
                ..seen(true, None)
            },
        ] {
            assert!(
                matches!(
                    decide(Some(&verifying), "op", seen),
                    Action::RollBack { kill: true, .. }
                ),
                "{seen:?}"
            );
        }
    }

    #[test]
    fn the_guard_leaves_once_the_update_ended_or_is_another_one() {
        for phase in [Phase::Complete, Phase::Failed] {
            let done = at(phase, Supervisor::None);
            assert!(matches!(
                decide(Some(&done), "op", seen(false, Some(99))),
                Action::Exit(_)
            ));
        }
        let other = at(Phase::Restarting, Supervisor::None);
        assert!(matches!(
            decide(Some(&other), "another", seen(false, Some(9))),
            Action::Exit(_)
        ));
        assert!(matches!(
            decide(None, "op", seen(false, Some(9))),
            Action::Exit(_)
        ));
        let old = Seen {
            lifetime_over: true,
            ..seen(true, None)
        };
        assert!(matches!(decide(Some(&other), "op", old), Action::Exit(_)));
    }

    #[test]
    fn a_deadline_is_kept_on_the_guards_own_clock() {
        let mut anchor = Anchor::default();
        let now = now_secs();
        assert!(!anchor.expired(Some(now + 60), Duration::from_secs(90), Duration::ZERO));
        assert!(anchor.expired(
            Some(now.saturating_sub(1)),
            Duration::from_secs(90),
            Duration::ZERO
        ));
        // Written far ahead (a clock set back): no more than its length from now.
        let mut ahead = Anchor::default();
        assert!(!ahead.expired(Some(now + 86_400), Duration::from_secs(1), Duration::ZERO));
        std::thread::sleep(Duration::from_millis(1100));
        assert!(ahead.expired(Some(now + 86_400), Duration::from_secs(1), Duration::ZERO));
        assert!(!Anchor::default().expired(None, Duration::from_secs(1), Duration::ZERO));
    }

    #[test]
    fn a_heartbeat_that_stops_changing_is_a_stall() {
        let mut beat = Beat {
            value: None,
            since: Instant::now(),
        };
        assert!(!beat.stalled(None, Duration::ZERO), "no heartbeat yet");
        assert!(!beat.stalled(Some(1), Duration::from_millis(200)));
        std::thread::sleep(Duration::from_millis(250));
        assert!(beat.stalled(Some(1), Duration::from_millis(200)));
        assert!(
            !beat.stalled(Some(2), Duration::from_millis(200)),
            "it moved"
        );
    }

    #[test]
    fn only_a_compose_state_record_is_guarded() {
        assert!(guarded_paths(Path::new("relative/engine-update.json")).is_err());
        assert!(guarded_paths(Path::new("/etc/passwd")).is_err());
        assert!(guarded_paths(Path::new("/p/.iii/compose/engine-update.json")).is_ok());
    }
}
