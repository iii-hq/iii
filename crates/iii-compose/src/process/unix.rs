// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Unix supervision: one process group per child, teardown by group.

use std::{process::ExitStatus, time::Duration};

use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use tokio::sync::watch;

use super::{BirthIdentity, Outcome, birth_identity};

/// A running child plus everything needed to end it safely.
#[derive(Debug)]
pub struct Supervised {
    pub pid: u32,
    /// Process group id. Equal to `pid`, since the child is spawned as a group
    /// leader — but kept explicit because it is what gets signalled.
    pub pgid: i32,
    pub birth: BirthIdentity,
    exit: ExitSource,
}

/// How this process's exit becomes observable.
///
/// A child we spawned is reaped by a task that publishes the status. One
/// adopted from a previous daemon is not our child at all, so `waitpid` would
/// answer ECHILD — its liveness has to be polled instead, and its status can
/// never be recovered.
#[derive(Debug)]
enum ExitSource {
    Reaped(watch::Receiver<Option<ExitStatus>>),
    Adopted,
}

/// How often an adopted process is checked for liveness. Only teardown and
/// supervision wait on this, so the interval trades promptness for idle cost.
const ADOPTED_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How often the group is re-checked while waiting for orphans to leave.
const SWEEP_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Spawns `command` as its own process group leader and starts reaping it.
///
/// The caller must not have taken the child's exit status elsewhere: this
/// function owns the reaping so that `stop` and `exit_watch` observe the same
/// event.
pub fn spawn_supervised(command: tokio::process::Command) -> std::io::Result<Supervised> {
    spawn_supervised_inner(command, false, false).map(|(child, _, _)| child)
}

/// Same, but with the child's stdout and stderr piped back instead of inherited.
///
/// Compose owns the prefix on a child's output: a worker should not have to
/// print its own name to be identifiable in a project of five.
pub fn spawn_supervised_piped(
    command: tokio::process::Command,
) -> std::io::Result<(Supervised, ChildOutput)> {
    spawn_supervised_inner(command, true, false).map(|(child, output, _)| (child, output))
}

/// Same, but preserves a caller-configured piped stdin and returns its writer.
/// Used only by the managed engine; worker spawns retain null stdin.
pub fn spawn_supervised_piped_with_stdin(
    command: tokio::process::Command,
) -> std::io::Result<(Supervised, ChildOutput, tokio::process::ChildStdin)> {
    let (child, output, stdin) = spawn_supervised_inner(command, true, true)?;
    let stdin = stdin.ok_or_else(|| std::io::Error::other("managed engine stdin was not piped"))?;
    Ok((child, output, stdin))
}

/// The child's output streams, when they were piped.
#[derive(Debug, Default)]
pub struct ChildOutput {
    pub stdout: Option<tokio::process::ChildStdout>,
    pub stderr: Option<tokio::process::ChildStderr>,
}

fn spawn_supervised_inner(
    mut command: tokio::process::Command,
    piped: bool,
    preserve_stdin: bool,
) -> std::io::Result<(Supervised, ChildOutput, Option<tokio::process::ChildStdin>)> {
    // Group leader: killpg then reaches the worker and everything it spawns.
    command.process_group(0);
    // Workers are background process-group leaders. Inheriting the daemon's
    // terminal stdin lets a read trigger SIGTTIN, leaving the child stopped in
    // `T` state while readiness waits forever. Workers communicate through iii,
    // never through Compose's controlling terminal.
    if !preserve_stdin {
        command.stdin(std::process::Stdio::null());
    }
    if piped {
        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
    }

    super::reaper::ensure();
    let mut child = spawn_retrying_text_file_busy(&mut command)?;
    let output = ChildOutput {
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
    };
    let stdin = child.stdin.take();
    let pid = child
        .id()
        .ok_or_else(|| std::io::Error::other("child exited before its pid could be read"))?;

    let (tx, exit) = watch::channel(None);
    iii_compose_base::task::spawn(async move {
        let status = child.wait().await;
        // A failed wait is reported as "gone": the process is no longer ours to
        // signal either way.
        let _ = tx.send(Some(status.unwrap_or_else(|_| exited_unknown())));
    });

    let birth = birth_identity(pid);
    super::reaper::announce(pid as i32, &birth);
    Ok((
        Supervised {
            pid,
            pgid: pid as i32,
            birth,
            exit: ExitSource::Reaped(exit),
        },
        output,
        stdin,
    ))
}

/// `exec` refuses a binary that some process still holds open for writing
/// (`ETXTBSY`): a worker build that just finished, `iii update` swapping the
/// engine, or, in tests, a stub written moments ago whose descriptor a
/// concurrent fork inherited for a few microseconds before its own exec. The
/// window is short, so retry with a growing pause (about half a second in
/// total) before reporting the failure.
fn spawn_retrying_text_file_busy(
    command: &mut tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    const ATTEMPTS: u64 = 10;
    let mut attempt = 0;
    loop {
        match command.spawn() {
            Err(err)
                if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < ATTEMPTS =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(10 * attempt));
            }
            other => return other,
        }
    }
}

impl Supervised {
    /// An inert handle using the real reaped-child poll path. Never stop it.
    #[cfg(test)]
    pub(crate) fn with_test_exit(pid: u32, exit: watch::Receiver<Option<ExitStatus>>) -> Self {
        Self {
            pid,
            pgid: pid as i32,
            birth: BirthIdentity::Unavailable,
            exit: ExitSource::Reaped(exit),
        }
    }

    /// Takes over a process a previous daemon left running.
    ///
    /// Returns `None` unless the PID still carries the identity recorded for
    /// it: a recycled PID belongs to somebody else, and signalling it would be
    /// the worst kind of bug this module exists to prevent.
    ///
    /// The process group is the PID itself — every child is spawned as a group
    /// leader, so adopting the leader adopts its descendants with it.
    pub fn adopt(pid: u32, recorded: &BirthIdentity) -> Option<Self> {
        if !is_same_process(pid, recorded) {
            return None;
        }
        super::reaper::announce(pid as i32, recorded);
        Some(Supervised {
            pid,
            pgid: pid as i32,
            birth: recorded.clone(),
            exit: ExitSource::Adopted,
        })
    }

    /// Whether this process was inherited rather than spawned here.
    pub fn is_adopted(&self) -> bool {
        matches!(self.exit, ExitSource::Adopted)
    }

    /// Resolves when the child exits. Multiple callers may wait independently.
    ///
    /// An adopted process reports [`exited_unknown`]: its real status went to
    /// the daemon that spawned it, and there is no way to ask the kernel for it
    /// after the fact.
    pub async fn wait(&self) -> ExitStatus {
        let mut exit = match &self.exit {
            ExitSource::Reaped(exit) => exit.clone(),
            ExitSource::Adopted => {
                while is_running(self.pid) {
                    tokio::time::sleep(ADOPTED_POLL_INTERVAL).await;
                }
                return exited_unknown();
            }
        };

        loop {
            if let Some(status) = *exit.borrow_and_update() {
                return status;
            }
            // The sender lives in the reaper task and is only dropped after it
            // sends, so a closed channel means the status was already observed.
            if exit.changed().await.is_err() {
                return exited_unknown();
            }
        }
    }

    /// Current state without blocking.
    pub fn poll(&self) -> Outcome {
        match &self.exit {
            ExitSource::Reaped(exit) => match *exit.borrow() {
                Some(status) => Outcome::Exited(status),
                None => Outcome::Running,
            },
            // A PID that is gone, or that came back as somebody else, is gone
            // to us either way.
            ExitSource::Adopted => {
                if is_same_process(self.pid, &self.birth) {
                    Outcome::Running
                } else {
                    Outcome::Exited(exited_unknown())
                }
            }
        }
    }

    /// SIGTERM the group, wait up to `grace`, then SIGKILL it. Returns the exit
    /// status once the child is gone.
    ///
    /// Ends with a sweep in every case. The leader exiting does not empty the
    /// group: `run: ./worker` is executed through a shell, and a shell that is
    /// killed leaves the worker it forked orphaned inside the same group,
    /// holding its port and its name. Returning on the leader's status alone
    /// was how a crashed container kept serving.
    pub async fn stop(&self, grace: Duration) -> ExitStatus {
        if let Outcome::Exited(status) = self.poll() {
            self.sweep_group(grace, false).await;
            return status;
        }

        signal_group(self.pgid, Signal::SIGTERM);
        let status = match tokio::time::timeout(grace, self.wait()).await {
            Ok(status) => status,
            Err(_) => {
                // Re-check identity before escalating: over a long grace the
                // leader may have exited and its PID gone to somebody else.
                match self.poll() {
                    Outcome::Exited(status) => status,
                    // A local process is never `Unknown`.
                    Outcome::Running | Outcome::Unknown => {
                        signal_group(self.pgid, Signal::SIGKILL);
                        self.wait().await
                    }
                }
            }
        };
        self.sweep_group(grace, true).await;
        status
    }

    /// [`stop`](Self::stop) with no runtime, for a drop: SIGTERM the group,
    /// up to `grace` for it to empty, then SIGKILL what is left. Blocks: run it
    /// on a thread of its own.
    pub fn stop_blocking(&self, grace: Duration) {
        // The rule of the reaper: a live leader must still be the recorded
        // process; a dead one's group holds only what was spawned into it.
        let ours = || {
            if is_running(self.pid) {
                is_same_process(self.pid, &self.birth)
            } else {
                group_has_members(self.pgid)
            }
        };
        if !ours() {
            return;
        }
        signal_group(self.pgid, Signal::SIGTERM);
        let deadline = std::time::Instant::now() + grace;
        // This can hold the only thread that would reap the leader, and an exited one that nobody
        // reaps still counts as a member of its group. The reaper task then reports "gone".
        let mut leader_is_child = matches!(self.exit, ExitSource::Reaped(_));
        loop {
            if leader_is_child {
                leader_is_child = matches!(
                    nix::sys::wait::waitpid(
                        Pid::from_raw(self.pid as i32),
                        Some(nix::sys::wait::WaitPidFlag::WNOHANG),
                    ),
                    Ok(nix::sys::wait::WaitStatus::StillAlive)
                );
            }
            if !group_has_members(self.pgid) || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(SWEEP_POLL_INTERVAL);
        }
        if group_has_members(self.pgid) && ours() {
            signal_group(self.pgid, Signal::SIGKILL);
        }
    }

    /// Ends whatever is still in the group after the leader is gone.
    ///
    /// Safe precisely because the leader's PID is free: a process group id is
    /// its leader's pid, and nothing can hold this one without having joined
    /// the group — which only our own spawns do. If the pid came back as
    /// somebody else, the group may be theirs, and nothing is signalled.
    ///
    /// `told`: the whole group had its SIGTERM already. A worker under `sh -c`
    /// outlives its shell while it ends the calls that it runs, and many
    /// programs take a second SIGTERM for "now", which would cut those calls.
    async fn sweep_group(&self, grace: Duration, told: bool) {
        if is_running(self.pid) || !group_has_members(self.pgid) {
            return;
        }

        if !told {
            signal_group(self.pgid, Signal::SIGTERM);
        }

        // These are not our children, so their exits are never reported to us:
        // emptiness of the group is the only observable.
        let deadline = tokio::time::Instant::now() + grace;
        while group_has_members(self.pgid) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(SWEEP_POLL_INTERVAL).await;
        }

        if group_has_members(self.pgid) {
            signal_group(self.pgid, Signal::SIGKILL);
        }
    }
}

/// Holding the handle is owning the group: while it lives, the reaper stops the
/// group if this process dies without doing so itself. Letting go hands it
/// back, which is what `abandon` relies on for children of another daemon.
impl Drop for Supervised {
    fn drop(&mut self) {
        super::reaper::withdraw(self.pgid);
    }
}

/// Whether any process of the group still runs. Signal 0 to a group answers
/// ESRCH when it is empty, and still answers for processes that have ended and
/// wait for a PID 1 that collects them late, or never does.
pub fn group_has_members(pgid: i32) -> bool {
    killpg(Pid::from_raw(pgid), None).is_ok() && !only_ended(pgid)
}

/// Whether all that is left of the group has ended. `false` where that can't
/// be told.
#[cfg(target_os = "linux")]
fn only_ended(pgid: i32) -> bool {
    let Ok(all) = std::fs::read_dir("/proc") else {
        return false;
    };
    let mut of_group = all.flatten().filter_map(|process| {
        let (ended, group) = state(&process.path())?;
        (group == pgid).then_some(ended)
    });
    of_group.next() == Some(true) && of_group.all(|ended| ended)
}

/// Whether the process of `/proc/<pid>` has ended and only waits to be
/// collected, and its group.
#[cfg(target_os = "linux")]
fn state(process: &std::path::Path) -> Option<(bool, i32)> {
    let stat = std::fs::read_to_string(process.join("stat")).ok()?;
    // `pid (name) state parent group ...`, and a name can hold anything.
    let mut stat = stat.rsplit_once(')')?.1.split_whitespace();
    let ended = stat.next()? == "Z";
    let group = stat.nth(1)?.parse().ok()?;
    // A program whose first thread has ended reads so too, while others run.
    let alone = || std::fs::read_dir(process.join("task")).is_ok_and(|all| all.count() <= 1);
    Some((ended && alone(), group))
}

#[cfg(not(target_os = "linux"))]
fn only_ended(_pgid: i32) -> bool {
    false
}

/// Signals a whole process group, ignoring "already gone".
pub fn signal_group(pgid: i32, signal: Signal) {
    let _ = killpg(Pid::from_raw(pgid), signal);
}

/// Signal 0: asks the kernel whether the PID exists without delivering
/// anything.
pub fn is_running(pid: u32) -> bool {
    nix::sys::signal::kill(Pid::from_raw(pid as i32), None).is_ok() && !has_ended(pid)
}

/// A process that has ended waits for its parent to collect it. Signal 0 still
/// answers for it, and under a PID 1 that never collects orphans (a container
/// without an init) it answers forever. macOS cannot read such a process's
/// start time, so there it already fails the birth check.
fn has_ended(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    let ended =
        state(std::path::Path::new(&format!("/proc/{pid}"))).is_some_and(|(ended, _)| ended);
    #[cfg(not(target_os = "linux"))]
    let ended = {
        let _ = pid;
        false
    };
    ended
}

/// Whether a PID recorded earlier still refers to the same process, and may
/// therefore be signalled. A recycled or unverifiable PID answers `false`.
pub fn is_same_process(pid: u32, recorded: &BirthIdentity) -> bool {
    recorded.matches(&birth_identity(pid))
}

/// Placeholder status for a child whose real status could not be collected.
/// Not a real exit code — callers only use it to mean "gone".
fn exited_unknown() -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    ExitStatus::from_raw(0)
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write as _,
        os::unix::fs::OpenOptionsExt,
        time::{Duration, Instant},
    };

    use super::spawn_supervised;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_group_whose_processes_have_ended_has_no_members() {
        use std::os::unix::process::CommandExt as _;
        let mut child = std::process::Command::new("sleep");
        let mut child = child.arg("30").process_group(0).spawn().unwrap();
        let group = child.id() as i32;
        assert!(super::group_has_members(group));
        // Ended, and not collected before the end of this test.
        child.kill().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while super::group_has_members(group) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!super::group_has_members(group));
        child.wait().unwrap();
    }

    /// The shell of `run:` dies at once, and the worker behind it is still ending its calls: a
    /// second SIGTERM would tell it to leave them.
    #[tokio::test]
    async fn a_worker_that_outlives_its_shell_is_told_once_to_stop() {
        let dir = tempfile::tempdir().unwrap();
        let worker = dir.path().join("worker.sh");
        let heard = dir.path().join("heard");
        std::fs::write(
            &worker,
            format!(
                "trap 'echo told >> {0}' TERM\necho up >> {0}\nn=0\nwhile [ $n -lt 40 ]; do sleep 0.02; grep -q told {0} && n=$((n+1)); done\necho ended >> {0}\n",
                heard.display()
            ),
        )
        .unwrap();
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(format!("sh {}; true", worker.display()));
        let child = spawn_supervised(command).unwrap();
        let said = || std::fs::read_to_string(&heard).unwrap_or_default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while said().is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        child.stop(Duration::from_secs(20)).await;
        assert_eq!(said(), "up\ntold\nended\n");
    }

    #[tokio::test]
    async fn spawn_retries_while_the_executable_is_still_open_for_writing() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("busy.sh");
        let mut writer = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o700)
            .open(&script)
            .unwrap();
        writer.write_all(b"#!/bin/sh\nexit 0\n").unwrap();
        writer.flush().unwrap();

        // Hold the write handle across the first attempts: exec answers
        // ETXTBSY until it is dropped.
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            drop(writer);
        });

        let started = Instant::now();
        let child = spawn_supervised(tokio::process::Command::new(&script))
            .expect("spawn should wait out ETXTBSY");
        release.join().unwrap();

        assert!(child.pid > 0);
        assert!(
            started.elapsed() >= Duration::from_millis(60),
            "spawn should have retried instead of succeeding before the writer closed"
        );
    }
}
