// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii observe`: the shell counterpart of `iii call`. It observes one function
//! on a running engine and prints each observation to stdout as one JSON line.
//!
//! An observer's target has to be a registered function, so the command
//! registers a sink of its own on its connection and points the observer at it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use iii_engine_base::DEFAULT_NAMESPACE;
use iii_sdk::protocol::observe_codes;
use iii_sdk::{
    InitOptions, ObserverReason, ObserverState, RegisterFunction, Source, register_worker,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::cli_call::{exec, streams::Interrupt};

#[derive(clap::Args, Debug, Clone)]
pub struct ObserveArgs {
    /// Function to observe (e.g. `state::on-changed`, `cron::on-tick`).
    #[arg(value_name = "FUNCTION_PATH")]
    pub function_path: String,

    /// Observer args, a JSON object for the worker that hosts the function
    /// (`--args '{"expression":"0 */5 * * * * *"}'` for `cron::on-tick`).
    /// `iii call <FUNCTION_PATH> --help` lists what the function takes.
    #[arg(long, value_name = "JSON", value_parser = json_object)]
    pub args: Option<Value>,

    /// Which calls are printed, a JSON object of explicit operators on the
    /// call's `input`, `output`, `caller` and `metadata`
    /// (`--filter '{"input.scope":{"$eq":"run"}}'`). Omit to print every call.
    #[arg(long, value_name = "JSON", value_parser = json_object)]
    pub filter: Option<Value>,

    /// Exit 0 once the first observation is printed.
    #[arg(long)]
    pub once: bool,

    /// Stop after this many milliseconds. Without `--once` that is a normal
    /// end (exit 0); with `--once` and no observation written by the end it
    /// exits 124. An engine not reached by then exits 1.
    #[arg(long, value_name = "MS")]
    pub timeout_ms: Option<u64>,

    /// Engine WebSocket address (`ws://host:port`). Overrides `III_URL` and
    /// the working directory's compose file. The local default is used when
    /// none of them supplies a URL. Encrypted (`wss://`) connections are not
    /// supported.
    #[arg(long, value_name = "URL")]
    pub engine: Option<String>,

    /// Namespace the function is hosted in. Omit for the engine's `default`
    /// namespace, also in a process with `III_NAMESPACE` set, as `iii call`
    /// resolves.
    #[arg(short = 'n', long, value_name = "NS")]
    pub namespace: Option<String>,
}

/// Parses `--args` and `--filter`: both are JSON objects, and anything else is
/// a usage error before the engine is reached.
fn json_object(raw: &str) -> Result<Value, String> {
    match serde_json::from_str(raw) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err("expected a JSON object".to_string()),
        Err(error) => Err(format!("invalid JSON: {error}")),
    }
}

/// How long the way out may spend disposing the observer: an engine that
/// stopped answering must not hold the exit.
const CLEANUP_GRACE: Duration = Duration::from_secs(2);

/// How long a connected observer may stay pending before the command says it
/// is waiting for a worker to host the function.
const WAITING_NOTICE: Duration = Duration::from_secs(2);

/// What `--once` exits with when `--timeout-ms` ran out first, as timeout(1).
const TIMED_OUT: i32 = 124;

/// How the command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// `--once` printed its observation, or stdout was closed.
    Done,
    /// `--timeout-ms` ran out.
    TimedOut,
    /// SIGINT or SIGTERM, by number.
    Interrupted(i32),
    /// Already reported on stderr.
    Failed,
}

fn exit_code(end: End, once: bool) -> i32 {
    match end {
        End::Done => 0,
        End::TimedOut if once => TIMED_OUT,
        End::TimedOut => 0,
        End::Interrupted(signal) => 128 + signal,
        End::Failed => 1,
    }
}

/// Messages the stderr writer holds while stderr is behind; more are dropped.
const NOTICE_QUEUE: usize = 32;

/// How long the exit waits for stderr to take the messages still queued.
const NOTICE_WAIT: Duration = Duration::from_millis(250);

enum Notice {
    Line(String),
    /// Answered once every message queued before it was written.
    Flushed(tokio::sync::oneshot::Sender<()>),
}

/// The command's messages for stderr once it runs, written in order by a
/// thread of their own: stderr is often the pipe stdout fills, and a write
/// into it that never returns must not hold the deadline or a signal. A
/// message that finds the queue full is dropped.
#[derive(Clone)]
struct Notices(std::sync::mpsc::SyncSender<Notice>);

impl Notices {
    fn spawn(mut out: impl std::io::Write + Send + 'static) -> Self {
        let (notices, queue) = std::sync::mpsc::sync_channel(NOTICE_QUEUE);
        std::thread::spawn(move || {
            for notice in queue {
                match notice {
                    Notice::Line(line) => {
                        let _ = out.write_all(format!("{line}\n").as_bytes());
                    }
                    Notice::Flushed(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self(notices)
    }

    fn say(&self, line: String) {
        let _ = self.0.try_send(Notice::Line(line));
    }

    /// Waits [`NOTICE_WAIT`] at most for stderr to take what is queued.
    async fn flush(&self) {
        let (done, flushed) = tokio::sync::oneshot::channel();
        if self.0.try_send(Notice::Flushed(done)).is_ok() {
            let _ = tokio::time::timeout(NOTICE_WAIT, flushed).await;
        }
    }
}

/// Observations the printer holds while stdout is behind.
const QUEUE: usize = 64;

/// How long a delivery waits for room in the queue before it is dropped.
/// Below the engine's 30 s activation timeout, so the sink's answer frees the
/// engine's in-flight slot, and the engine's own queue holds the rest. The
/// engine does not stop a handler it timed out, so an unbounded wait would
/// pile handlers up in memory.
const ADMIT_WAIT: Duration = Duration::from_secs(10);

/// The sink's way into the printer's queue.
#[derive(Clone)]
struct Admission {
    queue: tokio::sync::mpsc::Sender<Value>,
    /// One permit per delivery that may wait for room: as many as the queue
    /// holds. The bound is the command's own, whatever the engine's timeout.
    waiting: Arc<tokio::sync::Semaphore>,
    /// Shut by [`Self::close`]. Held while a delivery enters the queue, so
    /// none enters once `close` returned.
    open: Arc<Mutex<bool>>,
    dropped: Arc<AtomicU64>,
    notices: Notices,
}

impl Admission {
    fn new(capacity: usize, notices: Notices) -> (Self, tokio::sync::mpsc::Receiver<Value>) {
        let (queue, observations) = tokio::sync::mpsc::channel(capacity);
        let admission = Self {
            queue,
            waiting: Arc::new(tokio::sync::Semaphore::new(capacity)),
            open: Arc::new(Mutex::new(true)),
            dropped: Arc::default(),
            notices,
        };
        (admission, observations)
    }

    /// Queues one observation for the printer. One that finds no room within
    /// [`ADMIT_WAIT`], or finds as many deliveries already waiting as the
    /// queue holds, is dropped and fails, so the engine counts it; the first
    /// drop is said on stderr. After [`Self::close`] it is let go.
    async fn admit(&self, observation: Value) -> Result<(), iii_sdk::Error> {
        let room = match self.waiting.try_acquire() {
            Ok(_waiting) => tokio::time::timeout(ADMIT_WAIT, self.queue.reserve())
                .await
                .ok(),
            Err(_) => None,
        };
        let permit = match room {
            Some(Ok(permit)) => permit,
            // The printer is done: the command is ending.
            Some(Err(_)) => return Ok(()),
            None => {
                if self.dropped.fetch_add(1, Ordering::Relaxed) == 0 {
                    self.notices.say(format!(
                        "Warning: stdout is not read fast enough; observations that wait {} s, or find too many waiting, are dropped",
                        ADMIT_WAIT.as_secs()
                    ));
                }
                return Err(iii_sdk::Error::Handler(
                    "iii observe dropped the observation: its stdout is not read fast enough"
                        .to_string(),
                ));
            }
        };
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if *open {
            permit.send(observation);
        }
        Ok(())
    }

    /// Admits nothing more: the printer writes only what entered before.
    fn close(&self) {
        *self.open.lock().unwrap_or_else(PoisonError::into_inner) = false;
    }
}

/// The cutoff on the way out: admission closes first, then the printer is
/// told to stop. Closed here, not when the printer gets to `stop`, so a write
/// in progress lets nothing in.
fn cut_off(admission: &Admission, stop: tokio::sync::oneshot::Sender<()>) {
    admission.close();
    let _ = stop.send(());
}

/// Writes each observation to `out` as one line of compact JSON, flushed at
/// once so a pipe or a background reader sees it; with `once`, the first
/// only. A task of its own: a reader that stops reading blocks the write, and
/// that must not hold up `--timeout-ms` or a signal. `stop` takes no new
/// observations and writes the ones already accepted. Says whether it wrote a
/// line.
fn print_lines(
    mut out: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
    mut observations: tokio::sync::mpsc::Receiver<Value>,
    mut stop: tokio::sync::oneshot::Receiver<()>,
    once: bool,
) -> tokio::task::JoinHandle<std::io::Result<bool>> {
    iii_compose_base::task::spawn(async move {
        let mut stopping = false;
        let mut printed = false;
        loop {
            let observation = tokio::select! {
                biased;
                _ = &mut stop, if !stopping => {
                    stopping = true;
                    observations.close();
                    continue;
                }
                observation = observations.recv() => observation,
            };
            let Some(observation) = observation else {
                break;
            };
            out.write_all(format!("{observation}\n").as_bytes()).await?;
            out.flush().await?;
            printed = true;
            if once {
                break;
            }
        }
        Ok(printed)
    })
}

/// The printer's result, with a closed stdout (`iii observe ... | head -1`)
/// as a reader that has what it wanted.
fn printed(result: Result<std::io::Result<bool>, tokio::task::JoinError>) -> std::io::Result<bool> {
    match result.unwrap_or_else(|error| Err(std::io::Error::other(error))) {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(true),
        other => other,
    }
}

/// The printer's part of the way out: it writes what the sink already
/// accepted while `cleanup` runs, for [`CLEANUP_GRACE`] at most since a write
/// into a pipe nobody reads never returns, and is aborted after both. A line
/// it finished before the abort counts, also one finished after its grace
/// while `cleanup` still ran. `None`: it was cut off.
async fn drain(
    mut printer: tokio::task::JoinHandle<std::io::Result<bool>>,
    cleanup: impl std::future::Future,
) -> Option<std::io::Result<bool>> {
    let (drained, _) = tokio::join!(tokio::time::timeout(CLEANUP_GRACE, &mut printer), cleanup);
    let result = match drained {
        Ok(result) => result,
        Err(_) => {
            printer.abort();
            // At once: the printer's own result if it ended first.
            printer.await
        }
    };
    match result {
        Err(error) if error.is_cancelled() => None,
        result => Some(printed(result)),
    }
}

/// Runs `future` on a task of its own and stamps when it completed, however
/// late the caller gets to it.
fn stamped<F>(future: F) -> tokio::task::JoinHandle<(F::Output, tokio::time::Instant)>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    iii_compose_base::task::spawn(async move { (future.await, tokio::time::Instant::now()) })
}

/// How `--timeout-ms` ends the command: by when the engine was reached, not
/// by when the loop got to it. Reached later or not at all is a failure.
fn at_deadline(reached: Option<tokio::time::Instant>, deadline: tokio::time::Instant) -> End {
    match reached {
        Some(at) if at <= deadline => End::TimedOut,
        _ => End::Failed,
    }
}

/// Runs `iii observe` and returns its exit code.
pub async fn run(args: &ObserveArgs) -> i32 {
    // Reads `--engine`, `III_URL` and the compose file, and connects nowhere:
    // a failure is an address that cannot be used.
    let (address, port) = match crate::cli_call::endpoint(None, None, args.engine.as_deref()) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            eprintln!("Error: {error:#}");
            return 2;
        }
    };
    // Armed: the first signal disposes the observer before the exit, a second
    // one exits at once.
    let interrupt = match Interrupt::install() {
        Ok(interrupt) => interrupt,
        Err(error) => {
            eprintln!("Error: {error}");
            return 1;
        }
    };
    interrupt.arm();
    let notices = Notices::spawn(std::io::stderr());

    let url = format!("ws://{address}:{port}");
    let iii = register_worker(
        &url,
        InitOptions {
            headers: iii_compose_base::operator::command_header(&url),
            metadata: exec::cli_worker_metadata("observe"),
            identity: exec::CALL_IDENTITY,
            ..Default::default()
        },
    );

    // Bounded: while stdout is behind, deliveries wait for room a while, and
    // the engine's in-flight limit and queue hold the rest.
    let (admission, observations) = Admission::new(QUEUE, notices.clone());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut printer = print_lines(tokio::io::stdout(), observations, stopped, args.once);
    let mut printer_done = false;
    let deliver = admission.clone();
    let sink = iii.register_function(
        format!("cli::observe::{}", uuid::Uuid::new_v4()),
        RegisterFunction::new_async(move |observation: Value| {
            let deliver = deliver.clone();
            async move {
                deliver.admit(observation).await?;
                Ok::<_, iii_sdk::Error>(Value::Null)
            }
        })
        .description("Receives the observations of one `iii observe` process; internal.")
        // Not `private`: the engine refuses a private target. As mcp-server's
        // sink, `internal` keeps it out of `engine::functions::list` and
        // `trace_hidden` out of the Console's traces; nobody observes the
        // copies this process prints.
        .metadata(json!({ "internal": true, "trace_hidden": true }))
        .observable(false),
    );

    let namespace = args.namespace.as_deref().unwrap_or(DEFAULT_NAMESPACE);
    let mut source = Source::function(&args.function_path).namespace(namespace);
    if let Some(observer_args) = &args.args {
        source = source.args(observer_args.clone());
    }
    if let Some(filter) = &args.filter {
        source = source.filters(filter.clone());
    }
    let observer = iii.observe(source, sink.id.as_str());

    let (state_tx, mut states) = tokio::sync::mpsc::unbounded_channel();
    let seen = state_tx.clone();
    let _listener = observer.on_state_change(move |state, reason| {
        let _ = state_tx.send((state.clone(), reason.cloned()));
    });
    // A state reached before the listener existed is not replayed to it.
    let _ = seen.send((observer.state(), observer.reason()));

    // An engine that is not there leaves the observer pending for good: give
    // up after the same 30 s `iii call` waits for an answer.
    let mut connected = stamped({
        let iii = iii.clone();
        async move {
            iii.wait_until_registered(Duration::from_millis(exec::DEFAULT_TIMEOUT_MS))
                .await
        }
    });
    // When the engine answered the registration.
    let mut reached = None;
    let deadline_at = args
        .timeout_ms
        .map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
    let deadline = async {
        match deadline_at {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);

    let mut active = false;
    let mut said_waiting = false;
    // Set once the engine is reached; until then it never fires.
    let waiting = tokio::time::sleep(Duration::from_secs(365 * 24 * 60 * 60));
    tokio::pin!(waiting);
    let mut end = loop {
        tokio::select! {
            // The printer first: it ends once, so it starves nothing.
            biased;
            result = &mut printer => {
                printer_done = true;
                break match printed(result) {
                    Ok(_) => End::Done,
                    Err(error) => {
                        notices.say(format!("Error: could not write to stdout: {error}"));
                        End::Failed
                    }
                };
            }
            Some((state, reason)) = states.recv() => match state {
                ObserverState::Active if !active => {
                    active = true;
                    notices.say(format!(
                        "Observing {} in namespace {namespace} (observer {})",
                        args.function_path,
                        observer.id()
                    ));
                }
                // The function lost its last host: wait for another one, and
                // say so again in time.
                ObserverState::Pending if active => {
                    active = false;
                    said_waiting = false;
                    waiting
                        .as_mut()
                        .reset(tokio::time::Instant::now() + WAITING_NOTICE);
                }
                ObserverState::Error | ObserverState::Disposed => {
                    notices.say(refusal(&state, reason));
                    break End::Failed;
                }
                _ => {}
            },
            joined = &mut connected, if reached.is_none() => {
                let (result, at) = joined.unwrap_or_else(|error| {
                    (Err(iii_sdk::Error::Handler(error.to_string())), tokio::time::Instant::now())
                });
                if let Err(error) = result {
                    notices.say(format!("Error: could not reach the engine at {url}: {error}"));
                    break End::Failed;
                }
                reached = Some(at);
                waiting.as_mut().reset(tokio::time::Instant::now() + WAITING_NOTICE);
            }
            // The engine answers a pending observer without saying why, so the
            // notice goes by time: connected, and still not active.
            () = &mut waiting, if reached.is_some() && !active && !said_waiting => {
                said_waiting = true;
                notices.say(format!(
                    "No worker hosts {} in namespace {namespace} yet; waiting for one to register it",
                    args.function_path
                ));
            }
            // An engine not reached by then: that is not "nothing was observed".
            () = &mut deadline => {
                let end = deadline_at.map_or(End::Failed, |at| at_deadline(reached, at));
                if end == End::Failed {
                    notices.say(format!("Error: could not reach the engine at {url}"));
                }
                break end;
            }
            signal = interrupt.requested() => break End::Interrupted(signal),
        }
    };

    // The printer writes what the sink already accepted while the observer
    // goes, both within the grace.
    cut_off(&admission, stop);
    let dispose = tokio::time::timeout(CLEANUP_GRACE, observer.dispose());
    let drained = if printer_done {
        let _ = dispose.await;
        None
    } else {
        drain(printer, dispose).await
    };
    sink.unregister();
    iii.shutdown_async().await;

    if end == End::TimedOut {
        match drained {
            // `--once` whose line was written as the time ran out.
            Some(Ok(true)) if args.once => end = End::Done,
            Some(Err(error)) => {
                notices.say(format!("Error: could not write to stdout: {error}"));
                end = End::Failed;
            }
            _ => {}
        }
    }
    if end == End::TimedOut && args.once {
        notices.say(format!(
            "Error: no call of {} was observed within {} ms",
            args.function_path,
            args.timeout_ms.unwrap_or_default()
        ));
    }
    notices.flush().await;
    exit_code(end, args.once)
}

/// Why the observer failed: the engine's code and message, or the SDK's own
/// when the engine gave none.
fn refusal(state: &ObserverState, reason: Option<ObserverReason>) -> String {
    let reason = reason.unwrap_or_else(|| ObserverReason {
        code: if *state == ObserverState::Error {
            "OBSERVER_ERROR".to_string()
        } else {
            observe_codes::UNOBSERVED.to_string()
        },
        message: format!("the observer is {state}"),
    });
    format!("Error: {}: {}", reason.code, reason.message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn quiet() -> Notices {
        Notices::spawn(std::io::sink())
    }

    #[test]
    fn args_and_filter_take_a_json_object_only() {
        assert_eq!(
            json_object(r#"{"input.scope":{"$eq":"run"}}"#),
            Ok(json!({ "input.scope": { "$eq": "run" } }))
        );
        for raw in ["[1]", "\"text\"", "1", "null"] {
            assert_eq!(
                json_object(raw),
                Err("expected a JSON object".to_string()),
                "{raw}"
            );
        }
        let error = json_object("{not json").unwrap_err();
        assert!(error.starts_with("invalid JSON"), "{error}");
    }

    /// A stdout that is not read: a delivery that finds the queue full is
    /// dropped once it waited, and fails, instead of waiting for good.
    #[tokio::test(start_paused = true)]
    async fn a_delivery_that_finds_no_room_in_time_is_dropped_and_fails() {
        let (admission, _observations) = Admission::new(1, quiet());
        admission.admit(json!(0)).await.unwrap();
        for n in 1..=2 {
            let started = tokio::time::Instant::now();
            // A wait without a bound would leave paused time still: fail, not hang.
            let admitted = tokio::time::timeout(ADMIT_WAIT * 2, admission.admit(json!(n)))
                .await
                .expect("the wait is bounded");
            assert!(admitted.is_err(), "{n}");
            assert_eq!(started.elapsed(), ADMIT_WAIT, "{n}");
        }
        assert_eq!(admission.dropped.load(Ordering::Relaxed), 2);
    }

    /// However soon the engine frees a slot, no more deliveries wait than the
    /// queue holds: the next one is dropped at once.
    #[tokio::test(start_paused = true)]
    async fn no_more_deliveries_wait_than_the_queue_holds() {
        let (admission, _observations) = Admission::new(1, quiet());
        admission.admit(json!(0)).await.unwrap();
        let waiter = tokio::spawn({
            let admission = admission.clone();
            async move { admission.admit(json!(1)).await }
        });
        tokio::task::yield_now().await;

        let started = tokio::time::Instant::now();
        assert!(admission.admit(json!(2)).await.is_err());
        assert_eq!(started.elapsed(), Duration::ZERO);

        assert!(waiter.await.unwrap().is_err());
        assert_eq!(started.elapsed(), ADMIT_WAIT);
        assert_eq!(admission.dropped.load(Ordering::Relaxed), 2);
    }

    /// The way out: what entered before the cutoff is written, the line in
    /// progress and the one queued behind it, and nothing that comes after,
    /// though the printer was in a write when the cutoff came.
    #[tokio::test]
    async fn the_way_out_writes_what_was_admitted_before_the_cutoff_only() {
        // Far smaller than one line: the first write blocks until read.
        let (mut reader, writer) = tokio::io::duplex(8);
        let (admission, observations) = Admission::new(QUEUE, quiet());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let printer = print_lines(writer, observations, stopped, false);

        admission
            .admit(json!({ "n": 0, "fill": "x".repeat(64) }))
            .await
            .unwrap();
        // One byte read says the printer is in the write of the first line.
        let mut first = [0u8; 1];
        reader.read_exact(&mut first).await.unwrap();
        admission.admit(json!({ "n": 1 })).await.unwrap();
        cut_off(&admission, stop);
        admission.admit(json!({ "n": 2 })).await.unwrap();

        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        let mut written = first.to_vec();
        written.extend(rest);
        let written: Vec<u64> = String::from_utf8(written)
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap()["n"]
                    .as_u64()
                    .unwrap()
            })
            .collect();
        assert_eq!(written, [0, 1]);
        assert!(printer.await.unwrap().unwrap(), "it wrote lines");
    }

    #[test]
    fn once_without_an_observation_in_time_fails_and_a_plain_timeout_does_not() {
        assert_eq!(exit_code(End::TimedOut, true), 124);
        assert_eq!(exit_code(End::TimedOut, false), 0);
        assert_eq!(exit_code(End::Done, true), 0);
        assert_eq!(exit_code(End::Done, false), 0);
        assert_eq!(exit_code(End::Interrupted(2), false), 130);
        assert_eq!(exit_code(End::Interrupted(15), true), 143);
        assert_eq!(exit_code(End::Failed, false), 1);
    }

    /// A `--once` printer in the write of a line its reader does not take,
    /// with admission already cut off, and the reader that takes the rest.
    async fn blocked_printer() -> (
        tokio::task::JoinHandle<std::io::Result<bool>>,
        tokio::io::DuplexStream,
    ) {
        // Far smaller than the line: the write blocks until read.
        let (mut reader, writer) = tokio::io::duplex(8);
        let (admission, observations) = Admission::new(QUEUE, quiet());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let printer = print_lines(writer, observations, stopped, true);
        admission
            .admit(json!({ "fill": "x".repeat(64) }))
            .await
            .unwrap();
        let mut first = [0u8; 1];
        reader.read_exact(&mut first).await.unwrap();
        cut_off(&admission, stop);
        (printer, reader)
    }

    /// Reads all `reader` holds once `after` passed, and says whether that
    /// ended a whole line.
    fn read_after(
        after: Duration,
        mut reader: tokio::io::DuplexStream,
    ) -> tokio::task::JoinHandle<bool> {
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).await.unwrap();
            rest.ends_with(b"}\n")
        })
    }

    /// A line blocked at the deadline whose reader resumes within the grace
    /// is finished, and counts as written.
    #[tokio::test(start_paused = true)]
    async fn a_line_blocked_at_the_deadline_is_finished_within_the_grace() {
        let (printer, reader) = blocked_printer().await;
        let read = read_after(CLEANUP_GRACE / 2, reader);
        let cleanup = tokio::time::timeout(CLEANUP_GRACE, std::future::pending::<()>());
        assert!(matches!(drain(printer, cleanup).await, Some(Ok(true))));
        assert!(read.await.unwrap(), "the whole line was read");
    }

    /// A line finished after the printer's grace, while the rest of the way
    /// out still ran, reached stdout whole: it counts as written.
    #[tokio::test(start_paused = true)]
    async fn a_line_finished_while_the_cleanup_still_runs_counts() {
        let (printer, reader) = blocked_printer().await;
        let read = read_after(CLEANUP_GRACE + CLEANUP_GRACE / 4, reader);
        let cleanup = tokio::time::sleep(CLEANUP_GRACE + CLEANUP_GRACE / 2);
        assert!(matches!(drain(printer, cleanup).await, Some(Ok(true))));
        assert!(read.await.unwrap(), "the whole line was read");
    }

    /// A reader that never resumes: the printer is cut off when the grace
    /// ends, and nothing counts as written.
    #[tokio::test(start_paused = true)]
    async fn a_line_never_read_is_cut_off_at_the_end_of_the_grace() {
        let (printer, _reader) = blocked_printer().await;
        let started = tokio::time::Instant::now();
        let cleanup = tokio::time::timeout(CLEANUP_GRACE, std::future::pending::<()>());
        assert!(drain(printer, cleanup).await.is_none());
        assert_eq!(started.elapsed(), CLEANUP_GRACE);
    }

    /// The deadline judges the engine by when its registration completed:
    /// in time counts as reached and later does not, both read by the loop
    /// only after the deadline.
    #[tokio::test(start_paused = true)]
    async fn the_deadline_judges_the_engine_by_when_it_was_reached() {
        for (registered_after, end) in [
            (Duration::from_millis(500), End::TimedOut),
            (Duration::from_millis(1500), End::Failed),
        ] {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            let registered = stamped(tokio::time::sleep(registered_after));
            tokio::time::sleep(Duration::from_secs(3)).await;
            let ((), at) = registered.await.unwrap();
            assert_eq!(at_deadline(Some(at), deadline), end, "{registered_after:?}");
        }
        assert_eq!(at_deadline(None, tokio::time::Instant::now()), End::Failed);
    }

    /// A writer that never returns.
    struct Stuck(std::sync::mpsc::Receiver<()>);

    impl std::io::Write for Stuck {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A stderr that takes nothing holds up neither a message nor the exit:
    /// what does not fit is dropped, and the last wait is bounded.
    #[tokio::test(start_paused = true)]
    async fn messages_for_a_stuck_stderr_are_dropped_and_the_exit_waits_a_bounded_time() {
        let (_never, stuck) = std::sync::mpsc::channel();
        let notices = Notices::spawn(Stuck(stuck));
        notices.say("stuck".to_string());
        let started = tokio::time::Instant::now();
        notices.flush().await;
        assert_eq!(started.elapsed(), NOTICE_WAIT);
        for n in 0..NOTICE_QUEUE * 4 {
            notices.say(format!("{n}"));
        }
        notices.flush().await;
    }

    /// A writable stderr gets every message, in order, by the time the exit's
    /// wait returns.
    #[tokio::test]
    async fn messages_reach_a_writable_stderr_in_order() {
        let written = Arc::new(Mutex::new(Vec::new()));
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Shared {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let notices = Notices::spawn(Shared(written.clone()));
        for n in 0..3 {
            notices.say(format!("{n}"));
        }
        let (done, flushed) = tokio::sync::oneshot::channel();
        notices.0.send(Notice::Flushed(done)).unwrap();
        flushed.await.unwrap();
        assert_eq!(*written.lock().unwrap(), b"0\n1\n2\n");
    }
}
