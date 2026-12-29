// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! Windows supervision: one Job Object per child, teardown by job.
//!
//! A Job Object is the windows answer to a process group: terminating the job
//! terminates the worker and everything it spawned. The child also gets its own
//! console process group, so a graceful `CTRL_BREAK` can be delivered before the
//! job is terminated outright.
//!
//! Jobs deliberately do not use `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: workers
//! survive a daemon crash and are re-adopted on restart (see [`crate::state`]).
//! The managed engine uses a separate stdin lifeline instead.

use std::{process::ExitStatus, time::Duration};

use tokio::sync::watch;
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    System::{
        Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, GetConsoleProcessList},
        JobObjects::{AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject},
        Threading::{
            CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, GetProcessTimes, OpenProcess,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            TerminateProcess, WaitForSingleObject,
        },
    },
};

use super::{BirthIdentity, Outcome, birth_identity};

/// Owns a win32 handle and closes it exactly once.
#[derive(Debug)]
struct OwnedHandle(HANDLE);

// A win32 handle is a process-wide token, not thread-affine: moving one between
// threads is what every supervisor does.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// A running child plus everything needed to end it safely.
#[derive(Debug)]
pub struct Supervised {
    pub pid: u32,
    pub birth: BirthIdentity,
    /// `None` for an adopted process: the job belonged to the daemon that
    /// spawned it and died with it, so only the process itself can be reached.
    job: Option<OwnedHandle>,
    exit: ExitSource,
}

/// How this process's exit becomes observable.
///
/// A child we spawned is reaped by a task that publishes the status. One
/// adopted from a previous daemon is not our child, so its liveness has to be
/// polled and its status can never be recovered.
#[derive(Debug)]
enum ExitSource {
    Reaped(watch::Receiver<Option<ExitStatus>>),
    Adopted,
}

/// How often an adopted process is checked for liveness.
const ADOPTED_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Spawns `command` in its own job and console process group, and starts
/// reaping it.
pub fn spawn_supervised(command: tokio::process::Command) -> std::io::Result<Supervised> {
    spawn_supervised_inner(command, false, false).map(|(child, _, _)| child)
}

/// Same, but with the child's stdout and stderr piped back instead of inherited,
/// so compose can own the `[container]` tag on its output.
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
    // Its own console group: CTRL_BREAK can then be aimed at the child alone,
    // rather than at every process sharing the daemon's console.
    let mut flags = CREATE_NEW_PROCESS_GROUP;
    let mut console_pid = 0;
    // Detached/service parents have no console to inherit. Without this flag,
    // Windows creates a visible console for every engine, worker and hook.
    // Query attachment rather than GetConsoleWindow: a hidden console should
    // still be shared so CTRL_BREAK can reach the child's process group.
    if unsafe { GetConsoleProcessList(&mut console_pid, 1) } == 0 {
        flags |= CREATE_NO_WINDOW;
    }
    command.creation_flags(flags);
    // A worker is not an interactive child of Compose. Inheriting stdin can
    // block startup indefinitely and differs from daemon/service semantics.
    if !preserve_stdin {
        command.stdin(std::process::Stdio::null());
    }
    if piped {
        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
    }

    let mut child = command.spawn()?;
    let output = ChildOutput {
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
    };
    let stdin = child.stdin.take();
    let pid = child
        .id()
        .ok_or_else(|| std::io::Error::other("child exited before its pid could be read"))?;

    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        // Without a job there is no way to guarantee the worker's own children
        // come down with it, so refuse to supervise half-blind.
        let err = std::io::Error::last_os_error();
        return Err(kill_and_reap(child, err));
    }
    let job = OwnedHandle(job);
    let Some(handle) = child.raw_handle() else {
        let err = std::io::Error::other("child handle disappeared before job assignment");
        return Err(kill_and_reap(child, err));
    };
    if unsafe { AssignProcessToJobObject(job.0, handle as HANDLE) } == 0 {
        let err = std::io::Error::last_os_error();
        return Err(kill_and_reap(child, err));
    }

    let (tx, exit) = watch::channel(None);
    iii_compose_base::task::spawn(async move {
        let status = child.wait().await;
        let _ = tx.send(Some(status.unwrap_or_else(|_| exited_unknown())));
    });

    Ok((
        Supervised {
            pid,
            birth: birth_identity(pid),
            job: Some(job),
            exit: ExitSource::Reaped(exit),
        },
        output,
        stdin,
    ))
}

/// Ends a child that could not be placed under supervision, then keeps its
/// handle alive until the OS reports the exit. Cleanup failures are added to
/// the setup error returned to the caller.
fn kill_and_reap(mut child: tokio::process::Child, setup_error: std::io::Error) -> std::io::Error {
    let pid = child.id();
    let termination = child.start_kill().or_else(|start_error| {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return Ok(());
        }

        let handle = child.raw_handle().ok_or_else(|| {
            std::io::Error::other(format!(
                "start_kill failed ({start_error}) and the child handle is unavailable"
            ))
        })?;
        if unsafe { TerminateProcess(handle as HANDLE, 1) } == 0 {
            let fallback_error = std::io::Error::last_os_error();
            return Err(std::io::Error::other(format!(
                "start_kill failed ({start_error}); TerminateProcess also failed ({fallback_error})"
            )));
        }
        Ok(())
    });

    iii_compose_base::task::spawn(async move {
        if let Err(error) = child.wait().await {
            crate::report::line(&format!(
                "[compose] could not reap process {} after supervision setup failed: {error}",
                pid.map_or_else(|| "unknown".to_string(), |pid| pid.to_string())
            ));
        }
    });

    match termination {
        Ok(()) => setup_error,
        Err(cleanup_error) => std::io::Error::other(format!(
            "{setup_error}; failed to terminate the unsupervised child: {cleanup_error}"
        )),
    }
}

impl Supervised {
    /// An inert handle using the real reaped-child poll path. Never stop it.
    #[cfg(test)]
    pub(crate) fn with_test_exit(pid: u32, exit: watch::Receiver<Option<ExitStatus>>) -> Self {
        Self {
            pid,
            birth: BirthIdentity::Unavailable,
            job: None,
            exit: ExitSource::Reaped(exit),
        }
    }

    /// Takes over a process a previous daemon left running.
    ///
    /// Returns `None` unless the PID still carries the identity recorded for
    /// it: a recycled PID belongs to somebody else.
    ///
    /// Adoption is weaker here than on unix. The job object died with the
    /// daemon that created it, so descendants this process spawned are no
    /// longer reachable as a set — teardown ends this process and leaves any
    /// grandchildren behind.
    pub fn adopt(pid: u32, recorded: &BirthIdentity) -> Option<Self> {
        if !recorded.matches(&birth_identity(pid)) {
            return None;
        }
        Some(Supervised {
            pid,
            birth: recorded.clone(),
            job: None,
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
    /// the daemon that spawned it.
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
            ExitSource::Adopted => {
                if self.birth.matches(&birth_identity(self.pid)) {
                    Outcome::Running
                } else {
                    Outcome::Exited(exited_unknown())
                }
            }
        }
    }

    /// CTRL_BREAK first, then terminate once `grace` elapses — the whole job
    /// when we own one, the process alone when it was adopted.
    pub async fn stop(&self, grace: Duration) -> ExitStatus {
        if let Outcome::Exited(status) = self.poll() {
            return status;
        }

        unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.pid) };
        if let Ok(status) = tokio::time::timeout(grace, self.wait()).await {
            return status;
        }

        // Re-check identity before escalating: over a long grace the process
        // may have exited and its PID been handed to somebody else.
        if let Outcome::Exited(status) = self.poll() {
            return status;
        }

        match &self.job {
            // 1 becomes the exit code of every process left in the job. The
            // BOOL it returns is discarded on purpose: "already gone" is not a
            // failure here, and it is the arm that has a value at all — the
            // adopted path returns nothing.
            Some(job) => {
                unsafe { TerminateJobObject(job.0, 1) };
            }
            None => terminate_process(self.pid),
        }
        self.wait().await
    }
}

impl Supervised {
    /// [`stop`](Self::stop) with no runtime, for a drop: the job at once.
    pub fn stop_blocking(&self, _grace: Duration) {
        if let Outcome::Exited(_) = self.poll() {
            return;
        }
        match &self.job {
            Some(job) => {
                unsafe { TerminateJobObject(job.0, 1) };
            }
            None => terminate_process(self.pid),
        }
    }
}

/// Ends a single process by PID. Used only for adopted processes, which have
/// no job to terminate.
fn terminate_process(pid: u32) {
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return;
    }
    let handle = OwnedHandle(handle);
    unsafe { TerminateProcess(handle.0, 1) };
}

/// A job holding one short-lived process tree, for callers that manage their
/// own child (hooks) but still need to take its descendants down.
#[derive(Debug)]
pub struct JobHandle(OwnedHandle);

impl JobHandle {
    /// Kills every process still in the job.
    pub fn terminate(&self) {
        unsafe { TerminateJobObject(self.0.0, 1) };
    }
}

/// Puts an already-spawned child into a fresh job. `None` when the job could
/// not be created or the child has no handle left to assign.
pub fn attach_job(child: &tokio::process::Child) -> Option<JobHandle> {
    let handle = child.raw_handle()?;
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return None;
    }
    let job = OwnedHandle(job);
    if unsafe { AssignProcessToJobObject(job.0, handle as HANDLE) } == 0 {
        return None;
    }
    Some(JobHandle(job))
}

/// Process creation time as a raw FILETIME: the windows birth fingerprint.
pub fn creation_time(pid: u32) -> Option<u64> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let handle = OwnedHandle(handle);

    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = creation;
    let mut kernel = creation;
    let mut user = creation;
    let ok = unsafe { GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    Some(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
}

/// Whether the PID belongs to a process that has not exited yet. A handle that
/// cannot be opened is treated as gone.
pub fn is_running(pid: u32) -> bool {
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let handle = OwnedHandle(handle);
    // A zero timeout turns the wait into a state query: still waiting means
    // still running. Reading the exit code instead would misread a process that
    // legitimately exited with STILL_ACTIVE.
    let waited = unsafe { WaitForSingleObject(handle.0, 0) };
    waited == WAIT_TIMEOUT
}

fn exited_unknown() -> ExitStatus {
    use std::os::windows::process::ExitStatusExt;
    ExitStatus::from_raw(0)
}
