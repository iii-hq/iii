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
//! closes, launchd cleaning up a job) does not end it. Under a systemd service that would kill it
//! with the daemon (`KillMode=control-group`), it runs in a transient scope of its own.
//!
//! It acts only on a daemon two looks in a row saw gone ([`DEAD_LOOKS`]), and never starts one a
//! supervisor runs or its operator stopped. Under systemd or launchd it puts the old files back
//! and leaves the start to the supervisor: a start after a stop ends the update itself and
//! serves nothing, any other serves the old binary, and with none for a minute the guard ends the
//! update in the record. Without a supervisor it starts the old daemon only when no stop was
//! recorded, and ends a stopped one's update at once. A stop is read from the record and from the
//! marker beside it ([`record::mark_stop`]). A `kill -9` records nothing, so it counts as a crash.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use super::{
    record::{self, Held, Liveness, Loaded, Locked, Paths, Phase, Record, Supervisor, now_secs},
    restart, timeouts, trial,
};

/// Present in the environment of the process that should run [`run`], naming the record.
pub const ENV: &str = "III_COMPOSE_ENGINE_UPDATE_GUARD";

/// Long past any update's own deadlines: a restart (90 s), an up (15 min), a verification
/// (2 min) and a supervisor's start (1 min) come to under 20 minutes.
const LIFETIME: Duration = Duration::from_secs(30 * 60);

/// How many looks in a row must see the daemon gone before the guard acts on it: one look that
/// raced its exit, or could not read it, is no death.
pub(crate) const DEAD_LOOKS: u32 = 2;

/// Why the guard ends a rolled-back update without starting anything.
const SETTLE_STOPPED: &str = "the daemon was stopped by its operator: nothing starts it again";
const SETTLE_SUPERVISED: &str =
    "its supervisor did not start it again; the guard starts no supervised daemon";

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
    /// Start the old daemon: no supervisor runs it, and nobody stopped it.
    Start,
    /// End the rolled-back update in the record and leave, starting nothing: the operator
    /// stopped the daemon, or its supervisor starts it (or does not).
    Settle(String),
}

/// What the guard saw on one poll, each deadline already measured on its own clock.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Seen {
    /// This look saw the daemon run.
    pub alive: bool,
    /// How many looks in a row saw it gone; `0` when the last one saw it, or could not tell.
    pub dead_looks: u32,
    /// How long since the first of those looks.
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
    let stopped = record.no_restart;
    // Gone by `DEAD_LOOKS` looks in a row, the first of them `length` ago.
    let dead_for = |length: Duration| {
        seen.dead_looks >= DEAD_LOOKS && seen.dead_for.is_some_and(|dead| dead >= length)
    };
    // A hung daemon is stopped unless a look saw it gone; `stop` signals only the very process
    // the record names, so a look that could not tell does no harm.
    let kill = seen.dead_looks == 0;
    // A supervisor gets time to start it again, unless the operator stopped it.
    let grace = if supervised && !stopped {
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
            kill,
        },
        Phase::Verifying if seen.verify_expired => Action::RollBack {
            reason: format!("iii {to} did not verify its workers in time"),
            kill,
        },
        Phase::Verifying if seen.up_expired => Action::RollBack {
            reason: format!(
                "iii {to} did not bring the project up within {}s",
                limits.up.as_secs()
            ),
            kill,
        },
        Phase::Verifying if seen.stalled && seen.alive => Action::RollBack {
            reason: format!("iii {to} stopped responding while its project started"),
            kill: true,
        },
        Phase::Restarting | Phase::Verifying if dead_for(grace) => Action::RollBack {
            reason: if stopped {
                restart::stop_reason(record).to_string()
            } else {
                format!("iii {to} stopped before its workers were verified")
            },
            kill: false,
        },
        // The old daemon runs: it ends the update itself.
        Phase::RollingBack if seen.alive => Action::Wait,
        // Stopped with nothing to start it again: ended at once, so a later start serves.
        Phase::RollingBack if stopped && !supervised && dead_for(Duration::ZERO) => {
            Action::Settle(SETTLE_STOPPED.to_string())
        }
        // A supervisor restarts a daemon that a second stop ended (exit 130 is a failure to
        // `Restart=on-failure`): that start ends the update itself and serves nothing. Past the
        // wait none came (an explicit stop): ended here, so a later start serves.
        Phase::RollingBack if supervised && dead_for(limits.supervised_start) => Action::Settle(
            if stopped {
                SETTLE_STOPPED
            } else {
                SETTLE_SUPERVISED
            }
            .to_string(),
        ),
        Phase::RollingBack if !supervised && !stopped && dead_for(Duration::ZERO) => Action::Start,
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
    //
    // This first lock waits, unlike every later one: the old daemon is waiting for this guard to
    // write its pid and holds nothing meanwhile. A guard that cannot take it never reports, and
    // the old daemon then gives the update up before it swaps anything (fail-closed).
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
    let mut dead_looks = 0_u32;
    let (mut restart_at, mut verify_at, mut up_at) =
        (Anchor::default(), Anchor::default(), Anchor::default());
    let mut beat = Beat {
        value: None,
        since: Instant::now(),
    };
    loop {
        std::thread::sleep(limits.guard_poll);
        // Whatever goes wrong below, a guard never outlives its update by long.
        if started.elapsed() > LIFETIME {
            log("leaving: past its lifetime");
            return 1;
        }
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
        // A stop marked beside the record counts as one written in it.
        if let Some(current) = record.as_mut() {
            note_marked_stop(&paths, current);
        }
        let look = record.as_ref().map(Record::daemon_liveness);
        let alive = look == Some(Liveness::Alive);
        if look == Some(Liveness::Dead) {
            dead_looks += 1;
            dead_since = dead_since.or(Some(Instant::now()));
        } else {
            // Seen, or not known this time: the count starts again.
            dead_looks = 0;
            dead_since = None;
        }
        let seen = match &record {
            Some(current) => {
                let starting =
                    current.phase == Phase::Verifying && current.verify_deadline.is_none();
                Seen {
                    alive,
                    dead_looks,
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
                // Under the lock until it runs, and only if no stop was marked meanwhile.
                if note_marked_stop(&paths, record) {
                    continue;
                }
                match start(&paths, record) {
                    Ok(pid) => log(&format!("started iii {} again (pid {pid})", record.from)),
                    Err(error) => log(&format!("could not start iii {}: {error}", record.from)),
                }
                drop(locked);
                return 0;
            }
            (Action::Settle(why), Some(record)) => {
                let sequence = record.last_sequence + 1;
                let settled = trial::settle_locked(&locked, record, sequence);
                drop(locked);
                match settled {
                    Ok(_) => {
                        trial::drop_backup(&paths, record);
                        log(&format!(
                            "ended the update as rolled back, starting nothing: {why}"
                        ));
                        return 0;
                    }
                    Err(error) => {
                        log(&format!("could not end the update in its record: {error}"));
                        return 1;
                    }
                }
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

/// Takes a stop marked beside the record ([`record::mark_stop`]) for one written in it. Whether
/// one is.
fn note_marked_stop(paths: &Paths, record: &mut Record) -> bool {
    if !record.no_restart && record::stop_marked(paths, &record.operation_id) {
        record.no_restart = true;
    }
    record.no_restart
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
        use nix::sys::signal;
        // `same_process` already refused a pid no process has; checked again before a SIGKILL.
        if let Some(pid) = record::unix_pid(record.pid) {
            let _ = signal::kill(pid, signal::Signal::SIGKILL);
        }
    }
}

/// Starts the old daemon as it was started, writing where it wrote: from its saved copy when
/// the rollback could not put it back in place.
fn start(paths: &Paths, record: &Record) -> std::io::Result<u32> {
    use std::process::{Command, Stdio};

    let output = |path: &Option<PathBuf>| {
        path.as_ref()
            .and_then(|path| std::fs::OpenOptions::new().append(true).open(path).ok())
            .map_or_else(Stdio::inherit, Stdio::from)
    };
    let mut argv = record.argv.iter();
    let mut command = Command::new(restart::rollback_binary(paths, record));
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

    /// One look: alive, or gone for `looks` looks in a row, the first `secs` ago.
    fn seen(alive: bool, dead: Option<(u32, u64)>) -> Seen {
        Seen {
            alive,
            dead_looks: dead.map_or(0, |(looks, _)| looks),
            dead_for: dead.map(|(_, secs)| Duration::from_secs(secs)),
            ..Seen::default()
        }
    }

    /// The decision table of a daemon found gone: supervised or not, a stop recorded or not,
    /// one look or two, during the trial and after the rollback.
    #[test]
    fn the_guard_acts_on_a_death_two_looks_saw_and_starts_only_an_unsupervised_unstopped_daemon() {
        let limits = timeouts();
        // Long enough past any grace or supervisor wait.
        let long = limits
            .supervised_grace
            .max(limits.supervised_start)
            .as_secs();
        for supervisor in [Supervisor::None, Supervisor::Systemd, Supervisor::Launchd] {
            let supervised = supervisor != Supervisor::None;
            for stopped in [false, true] {
                for looks in [1, 2] {
                    let case = format!("{supervisor:?}, stopped {stopped}, {looks} look(s)");
                    let gone = seen(false, Some((looks, long)));
                    for phase in [Phase::Restarting, Phase::Verifying] {
                        let mut trial = at(phase, supervisor);
                        trial.no_restart = stopped;
                        let action = decide(Some(&trial), "op", gone);
                        if looks < DEAD_LOOKS {
                            assert_eq!(action, Action::Wait, "{phase:?}, {case}");
                        } else {
                            // A stop and a crash are told apart, word for word.
                            let reason = if stopped {
                                restart::stop_reason(&trial).to_string()
                            } else {
                                format!("iii {} stopped before its workers were verified", trial.to)
                            };
                            assert_eq!(
                                action,
                                Action::RollBack {
                                    reason,
                                    kill: false
                                },
                                "{phase:?}, {case}"
                            );
                        }
                    }
                    let mut rolled = at(Phase::RollingBack, supervisor);
                    rolled.no_restart = stopped;
                    let action = decide(Some(&rolled), "op", gone);
                    let expected = match (looks >= DEAD_LOOKS, supervised, stopped) {
                        (false, _, _) => Action::Wait,
                        (true, false, false) => Action::Start,
                        (true, _, true) => Action::Settle(SETTLE_STOPPED.to_string()),
                        (true, true, false) => Action::Settle(SETTLE_SUPERVISED.to_string()),
                    };
                    assert_eq!(action, expected, "after the rollback, {case}");
                    // Just gone: a supervisor gets its time to start it again, stopped or not;
                    // with none, a stopped daemon's update ends at once.
                    let just = decide(Some(&rolled), "op", seen(false, Some((looks, 0))));
                    let expected = match (looks >= DEAD_LOOKS, supervised, stopped) {
                        (true, false, true) => Action::Settle(SETTLE_STOPPED.to_string()),
                        (true, false, false) => Action::Start,
                        _ => Action::Wait,
                    };
                    assert_eq!(just, expected, "just gone after the rollback, {case}");
                    // Seen running: the old daemon ends the update itself.
                    assert_eq!(
                        decide(Some(&rolled), "op", seen(true, None)),
                        Action::Wait,
                        "{case}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_stop_recorded_during_the_trial_is_the_rollbacks_reason() {
        let mut stopped = at(Phase::Verifying, Supervisor::None);
        stopped.no_restart = true;
        assert!(matches!(
            decide(Some(&stopped), "op", seen(false, Some((2, 0)))),
            Action::RollBack { reason, .. } if reason == restart::STOPPED_ON_TRIAL
        ));
        // Stopped before the new binary ever counted a start: said so.
        let mut early = at(Phase::Restarting, Supervisor::None);
        early.no_restart = true;
        assert!(matches!(
            decide(Some(&early), "op", seen(false, Some((2, 0)))),
            Action::RollBack { reason, .. } if reason == restart::STOPPED_BEFORE_SWAP
        ));
        // A stop marked beside the record, not in it, is one.
        let state = tempfile::tempdir().unwrap();
        let paths = Paths::in_dir(state.path());
        let mut marked = at(Phase::Verifying, Supervisor::None);
        assert!(!note_marked_stop(&paths, &mut marked));
        record::mark_stop(&paths, &marked.operation_id);
        assert!(note_marked_stop(&paths, &mut marked) && marked.no_restart);
        let crashed = at(Phase::Verifying, Supervisor::None);
        assert!(matches!(
            decide(Some(&crashed), "op", seen(false, Some((2, 0)))),
            Action::RollBack { reason, .. } if reason.contains("stopped before its workers")
        ));
    }

    #[test]
    fn a_supervisor_gets_time_to_restart_the_daemon_first() {
        let limits = timeouts();
        let restarting = at(Phase::Restarting, Supervisor::Systemd);
        assert_eq!(
            decide(Some(&restarting), "op", seen(false, Some((2, 1)))),
            Action::Wait
        );
        assert!(matches!(
            decide(
                Some(&restarting),
                "op",
                seen(false, Some((2, limits.supervised_grace.as_secs())))
            ),
            Action::RollBack { .. }
        ));
        // Stopped by its operator: no grace, its supervisor will not start it.
        let mut stopped = restarting.clone();
        stopped.no_restart = true;
        assert!(matches!(
            decide(Some(&stopped), "op", seen(false, Some((2, 0)))),
            Action::RollBack { .. }
        ));
        let rolling = at(Phase::RollingBack, Supervisor::Launchd);
        assert_eq!(
            decide(
                Some(&rolling),
                "op",
                seen(false, Some((2, limits.supervised_grace.as_secs())))
            ),
            Action::Wait
        );
        assert!(matches!(
            decide(
                Some(&rolling),
                "op",
                seen(false, Some((2, limits.supervised_start.as_secs())))
            ),
            Action::Settle(_)
        ));
    }

    #[test]
    fn a_look_that_cannot_tell_is_neither_alive_nor_dead() {
        // What the loop makes of an unreadable look: not alive, and no look seen gone.
        let unknown = seen(false, None);
        let rolling = at(Phase::RollingBack, Supervisor::None);
        assert_eq!(decide(Some(&rolling), "op", unknown), Action::Wait);
        let verifying = at(Phase::Verifying, Supervisor::None);
        assert_eq!(decide(Some(&verifying), "op", unknown), Action::Wait);
        // Past a deadline it still rolls back, and `stop` checks who it signals.
        let late = Seen {
            verify_expired: true,
            ..unknown
        };
        assert!(matches!(
            decide(Some(&verifying), "op", late),
            Action::RollBack { kill: true, .. }
        ));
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
                decide(Some(&done), "op", seen(false, Some((2, 99)))),
                Action::Exit(_)
            ));
        }
        let other = at(Phase::Restarting, Supervisor::None);
        assert!(matches!(
            decide(Some(&other), "another", seen(false, Some((2, 9)))),
            Action::Exit(_)
        ));
        assert!(matches!(
            decide(None, "op", seen(false, Some((2, 9)))),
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

    // Unix only: Windows refuses every engine update before it touches a file.
    #[cfg(unix)]
    #[test]
    fn only_a_compose_state_record_is_guarded() {
        assert!(guarded_paths(Path::new("relative/engine-update.json")).is_err());
        assert!(guarded_paths(Path::new("/etc/passwd")).is_err());
        assert!(guarded_paths(Path::new("/p/.iii/compose/engine-update.json")).is_ok());
    }
}
