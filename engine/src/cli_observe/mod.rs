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

use iii::protocol::DEFAULT_NAMESPACE;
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
    /// Shut by [`Self::close`]. Held while a delivery enters the queue, so
    /// none enters once `close` returned.
    open: Arc<Mutex<bool>>,
    dropped: Arc<AtomicU64>,
}

impl Admission {
    fn new(capacity: usize) -> (Self, tokio::sync::mpsc::Receiver<Value>) {
        let (queue, observations) = tokio::sync::mpsc::channel(capacity);
        let admission = Self {
            queue,
            open: Arc::new(Mutex::new(true)),
            dropped: Arc::default(),
        };
        (admission, observations)
    }

    /// Queues one observation for the printer. One that finds no room within
    /// [`ADMIT_WAIT`] is dropped and fails, so the engine counts it; the first
    /// drop is said on stderr. After [`Self::close`] it is let go.
    async fn admit(&self, observation: Value) -> Result<(), iii_sdk::Error> {
        let permit = match tokio::time::timeout(ADMIT_WAIT, self.queue.reserve()).await {
            Ok(Ok(permit)) => permit,
            // The printer is done: the command is ending.
            Ok(Err(_)) => return Ok(()),
            Err(_) => {
                if self.dropped.fetch_add(1, Ordering::Relaxed) == 0 {
                    // Off the runtime: stderr is often the same unread pipe or
                    // tty, and a blocked worker would hold up the deadline and
                    // the signals. The exit does not wait for this thread.
                    tokio::task::spawn_blocking(|| {
                        eprintln!(
                            "Warning: stdout is not read fast enough; observations that wait {} s are dropped",
                            ADMIT_WAIT.as_secs()
                        );
                    });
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
    tokio::spawn(async move {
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

    let url = format!("ws://{address}:{port}");
    let iii = register_worker(
        &url,
        InitOptions {
            metadata: exec::cli_worker_metadata("observe"),
            identity: exec::CALL_IDENTITY,
            ..Default::default()
        },
    );

    // Bounded: while stdout is behind, deliveries wait for room a while, and
    // the engine's in-flight limit and queue hold the rest.
    let (admission, observations) = Admission::new(QUEUE);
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
    let connected = iii.wait_until_registered(Duration::from_millis(exec::DEFAULT_TIMEOUT_MS));
    tokio::pin!(connected);
    let mut connecting = true;
    let deadline = async {
        match args.timeout_ms {
            Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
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
                        eprintln!("Error: could not write to stdout: {error}");
                        End::Failed
                    }
                };
            }
            Some((state, reason)) = states.recv() => match state {
                ObserverState::Active if !active => {
                    active = true;
                    eprintln!(
                        "Observing {} in namespace {namespace} (observer {})",
                        args.function_path,
                        observer.id()
                    );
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
                    report(&state, reason);
                    break End::Failed;
                }
                _ => {}
            },
            result = &mut connected, if connecting => {
                connecting = false;
                if let Err(error) = result {
                    eprintln!("Error: could not reach the engine at {url}: {error}");
                    break End::Failed;
                }
                waiting.as_mut().reset(tokio::time::Instant::now() + WAITING_NOTICE);
            }
            // The engine answers a pending observer without saying why, so the
            // notice goes by time: connected, and still not active.
            () = &mut waiting, if !connecting && !active && !said_waiting => {
                said_waiting = true;
                eprintln!(
                    "No worker hosts {} in namespace {namespace} yet; waiting for one to register it",
                    args.function_path
                );
            }
            // No engine answered yet: that is not "nothing was observed".
            () = &mut deadline => break if connecting {
                eprintln!("Error: could not reach the engine at {url}");
                End::Failed
            } else {
                End::TimedOut
            },
            signal = interrupt.requested() => break End::Interrupted(signal),
        }
    };

    // The printer writes what the sink already accepted while the observer
    // goes, both within the grace: a write into a pipe nobody reads never
    // returns, so the printer is aborted after it.
    cut_off(&admission, stop);
    let drain = async {
        if printer_done {
            None
        } else {
            tokio::time::timeout(CLEANUP_GRACE, &mut printer).await.ok()
        }
    };
    let (drained, _) = tokio::join!(
        drain,
        tokio::time::timeout(CLEANUP_GRACE, observer.dispose())
    );
    printer.abort();
    sink.unregister();
    iii.shutdown_async().await;

    if end == End::TimedOut {
        match drained.map(printed) {
            // `--once` whose line was written as the time ran out.
            Some(Ok(true)) if args.once => end = End::Done,
            Some(Err(error)) => {
                eprintln!("Error: could not write to stdout: {error}");
                end = End::Failed;
            }
            _ => {}
        }
    }
    if end == End::TimedOut && args.once {
        eprintln!(
            "Error: no call of {} was observed within {} ms",
            args.function_path,
            args.timeout_ms.unwrap_or_default()
        );
    }
    exit_code(end, args.once)
}

/// Prints why the observer failed: the engine's code and message, or the
/// SDK's own when the engine gave none.
fn report(state: &ObserverState, reason: Option<ObserverReason>) {
    let reason = reason.unwrap_or_else(|| ObserverReason {
        code: if *state == ObserverState::Error {
            "OBSERVER_ERROR".to_string()
        } else {
            observe_codes::UNOBSERVED.to_string()
        },
        message: format!("the observer is {state}"),
    });
    eprintln!("Error: {}: {}", reason.code, reason.message);
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let (admission, _observations) = Admission::new(1);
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

    /// The way out: what entered before the cutoff is written, the line in
    /// progress and the one queued behind it, and nothing that comes after,
    /// though the printer was in a write when the cutoff came.
    #[tokio::test]
    async fn the_way_out_writes_what_was_admitted_before_the_cutoff_only() {
        use tokio::io::AsyncReadExt;

        // Far smaller than one line: the first write blocks until read.
        let (mut reader, writer) = tokio::io::duplex(8);
        let (admission, observations) = Admission::new(QUEUE);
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
}
