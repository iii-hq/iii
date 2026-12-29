// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What the worker under test dials in place of the engine, only when a case has a call that
//! fails or waits: a listener on the loopback of the host, in the process of the check.
//!
//! It passes each byte as it came, but for two things: a call that an entry names, and after a
//! restart the start time in the answer of `engine::workers::list`. A call that waits goes on with
//! the same bytes, after what the worker sent since. The relay has no token and gives no
//! right: the engine reads the ones of the worker, and records each call that it gets. A message
//! that the relay cannot read goes no further, and ends the check ([`Relay::readable`]).
//!
//! The engine of a peer has one more ([`Relay::beside`]), with the state of the same step. Only the
//! engine of the check starts again.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use super::super::error::FxError;
use super::super::mocks::Destination;
use super::frames::{Frame, MESSAGE_MAX};
use super::{CallError, CallFail, CallWait};

/// The answer that has the start time of the engine.
const WORKERS: &str = "engine::workers::list";
/// The connections that carry no call: telemetry, and the data of a channel.
const NO_CALLS: [&str; 2] = ["/otel", "/ws/channels/"];
/// What the engine calls too for a worker that enqueues a call.
pub const ENQUEUE: &str = "engine::queue::enqueue";
/// The most bytes of the head of a request.
const HEAD_MAX: u64 = 64 << 10;
/// The time that the engine has to read what the worker sent before the end of its connection.
const DRAIN: Duration = Duration::from_secs(5);
/// The time that a call has to go on after its wait. A loaded host can need long for a large one.
pub const GO_ON: Duration = Duration::from_secs(30);
/// The time that the worker has to see the end of its connection.
const LAST: Duration = Duration::from_secs(1);

/// A call that went no further: an entry named it, or it came on a connection that the check had
/// closed.
#[derive(Clone, Debug, PartialEq)]
pub struct Stopped {
    /// The peer whose engine did not get it. None: the engine of the check.
    pub peer: Option<Destination>,
    pub at_ms: u64,
    pub function_id: String,
    pub namespace: Option<String>,
    pub payload: Value,
    /// The function whose handler made the call, as the SDK says.
    pub caller_function: Option<String>,
    /// None: the worker waits for no answer.
    pub invocation_id: Option<String>,
}

/// What the entries of a step did.
#[derive(Debug, Default)]
pub struct Taken {
    pub stopped: Vec<Stopped>,
    /// The places of the entries that happened: of `fails`, and of `during`.
    pub happened: BTreeSet<usize>,
    pub waited: BTreeSet<usize>,
    pub restarts: u64,
}

/// What a step waits for after the answer of the case: a job can make its call later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    /// A restart at a call of this function.
    Restart(String),
    /// A call that fails, or the one after the last restart.
    Call,
    Nothing,
}

/// A function on the engine of a peer, or on the one of the check.
type Place = (Option<Destination>, String);

#[derive(Default)]
struct State {
    entries: Vec<CallFail>,
    waits: Vec<CallWait>,
    /// The places in `waits` whose call waits now.
    held: BTreeSet<usize>,
    /// The calls that the connections keep: the ones of `held`, and each one that may go on, until
    /// it did.
    kept: Vec<Place>,
    /// How many calls the step has of each function of an entry, on each engine.
    calls: BTreeMap<Place, u64>,
    taken: Taken,
    /// The start time of the engine after a restart.
    started_at_ms: Option<u64>,
    /// The engine, and why the relay could not read a message to or from it.
    unreadable: Option<String>,
}

struct Shared {
    /// The port of the engine on the loopback.
    engine: u16,
    /// The peer of this engine. None: it is the one of the check.
    peer: Option<Destination>,
    /// One for all relays of the check.
    state: Arc<Mutex<State>>,
    /// It goes up when each connection to this engine closes.
    cut: watch::Sender<u64>,
    /// It goes up after each change of [`State::held`].
    turn: Arc<watch::Sender<u64>>,
}

/// Dropping it closes each connection.
pub struct Relay {
    /// Its port on 127.0.0.1.
    pub port: u16,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Relay {
    /// `engine`: the port that the worker dials without a relay.
    pub async fn start(engine: u16) -> io::Result<Relay> {
        Relay::listen(Shared {
            engine,
            peer: None,
            state: Arc::default(),
            cut: watch::Sender::new(0),
            turn: Arc::new(watch::Sender::new(0)),
        })
        .await
    }

    /// One more, to the engine of `peer` on the port `engine`. This one has the step of the two.
    pub async fn beside(&self, engine: u16, peer: Destination) -> io::Result<Relay> {
        Relay::listen(Shared {
            engine,
            peer: Some(peer),
            state: self.shared.state.clone(),
            cut: watch::Sender::new(0),
            turn: self.shared.turn.clone(),
        })
        .await
    }

    async fn listen(shared: Shared) -> io::Result<Relay> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(shared);
        let task = iii_compose_base::task::spawn(accept(listener, shared.clone()));
        Ok(Relay { port, shared, task })
    }

    /// Starts a step with the entries of its case.
    pub fn open(&self, entries: &[CallFail]) {
        let mut state = self.shared.state();
        state.entries = entries.to_vec();
        state.calls.clear();
        // One that came after the end of the last step is of this one.
        let stopped = std::mem::take(&mut state.taken.stopped);
        state.taken = Taken {
            stopped,
            ..Taken::default()
        };
    }

    /// After [`Relay::open`]: the calls of the step that wait, before an entry can make them fail.
    pub fn hold(&self, waits: &[CallWait]) {
        self.shared.state().waits = waits.to_vec();
    }

    /// The places of the calls that wait: as soon as there is one.
    pub async fn waiting(&self) -> BTreeSet<usize> {
        let mut turn = self.shared.turn.subscribe();
        loop {
            let held = self.shared.state().held.clone();
            if !held.is_empty() {
                return held;
            }
            // The sender is in `shared`.
            let _ = turn.changed().await;
        }
    }

    /// These calls wait no more: they go on.
    pub fn go(&self, calls: &BTreeSet<usize>) {
        self.shared.state().held.retain(|at| !calls.contains(at));
        self.shared.turned();
    }

    /// Whether each call that must wait came, and none waits now.
    pub fn is_done(&self) -> bool {
        let state = self.shared.state();
        state.held.is_empty() && state.taken.waited.len() == state.waits.len()
    }

    /// From now on no call of the step waits. Each one that waits is still of this step: it goes on,
    /// or an entry makes it fail, before this returns. So [`Relay::close`] leaves none for the next
    /// step. An error when one did not go on in `limit`.
    pub async fn let_all_go(&self, limit: Duration) -> Result<(), FxError> {
        let mut turn = self.shared.turn.subscribe();
        {
            let mut state = self.shared.state();
            state.waits.clear();
            state.held.clear();
        }
        self.shared.turned();
        let gone = async {
            while !self.shared.state().kept.is_empty() {
                // The sender is in `shared`.
                let _ = turn.changed().await;
            }
        };
        let _ = tokio::time::timeout(limit, gone).await;
        let still = self.shared.state().kept.first().cloned();
        let Some((peer, function)) = still else {
            return Ok(());
        };
        Err(FxError::EngineFailed {
            message: format!(
                "a call of `{function}` to {} waited, and did not go on in {} s after its wait. So \
                 the check does not know what the worker did. Run it again on a host with less load, \
                 or give the call a smaller payload.",
                engine_of(peer.as_ref()),
                limit.as_secs()
            ),
            log: None,
        })
    }

    /// Ends a step: no call fails or waits any more.
    pub fn close(&self) -> Taken {
        let taken = {
            let mut state = self.shared.state();
            state.entries.clear();
            state.waits.clear();
            state.held.clear();
            std::mem::take(&mut state.taken)
        };
        self.shared.turned();
        taken
    }

    /// How many restarts the step has until now.
    pub fn restarts(&self) -> u64 {
        self.shared.state().taken.restarts
    }

    /// The calls of the functions of the entries until now: more, when one came.
    pub fn calls(&self) -> u64 {
        self.shared.state().calls.values().sum()
    }

    pub fn pending(&self) -> Pending {
        let state = self.shared.state();
        let calls = |entry: &CallFail| {
            let place = (entry.peer.clone(), entry.function.clone());
            state.calls.get(&place).copied().unwrap_or(0)
        };
        let did = |entry: &CallFail| match entry.until() {
            Some(until) => calls(entry) >= until,
            None => calls(entry) > entry.after,
        };
        let entries = || state.entries.iter();
        if let Some(entry) = entries().find(|entry| entry.is_restart() && !did(entry)) {
            return Pending::Restart(entry.function.clone());
        }
        let more = |entry: &CallFail| {
            let until = entry.until().filter(|_| entry.is_restart());
            until.is_some_and(|until| calls(entry) <= until)
        };
        if entries().any(|entry| !did(entry) || more(entry)) {
            Pending::Call
        } else {
            Pending::Nothing
        }
    }

    /// An error when a message came that the relay could not read, since the start.
    pub fn readable(&self) -> Result<(), FxError> {
        match &self.shared.state().unreadable {
            None => Ok(()),
            Some(why) => Err(FxError::EngineFailed {
                message: format!(
                    "the check cannot read a message between the worker under test and {why}. So it \
                     does not know what the worker did."
                ),
                log: None,
            }),
        }
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Never with the lock of the state: who hears it takes that lock.
    fn turned(&self) {
        self.turn.send_modify(|turn| *turn += 1);
    }

    fn close_all(&self) {
        self.cut.send_modify(|cut| *cut += 1);
    }

    fn cannot_read(&self, why: &str) -> io::Error {
        let engine = engine_of(self.peer.as_ref());
        let mut state = self.state();
        state
            .unreadable
            .get_or_insert_with(|| format!("{engine}: {why}"));
        drop(state);
        self.close_all();
        io::Error::other(why.to_string())
    }

    /// What becomes of a message of the worker. `is_closed`: of one on a connection that the check
    /// closed. It is lost, and a call is in the record all the same.
    fn verdict(&self, message: &[u8], is_closed: bool) -> Result<Verdict, String> {
        #[derive(Deserialize)]
        struct Kind<'a> {
            #[serde(borrow, rename = "type")]
            kind: Cow<'a, str>,
        }
        let not_read = |error: serde_json::Error| format!("a message that is no JSON: {error}");
        let kind: Kind = serde_json::from_slice(message).map_err(not_read)?;
        let passes = match is_closed {
            true => Verdict::Answer(None),
            false => Verdict::Pass,
        };
        if kind.kind != "invokefunction" {
            return Ok(passes);
        }
        let call: Call = serde_json::from_slice(message).map_err(not_read)?;
        // A call through an observer: it is of the observer.
        if call.activation.is_some() {
            return Ok(passes);
        }
        let mut state = self.state();
        if is_closed {
            let stopped = call.stopped(self.peer.as_ref());
            if call.action_is("enqueue") {
                state.taken.stopped.push(Stopped {
                    function_id: ENQUEUE.into(),
                    ..stopped.clone()
                });
            }
            state.taken.stopped.push(stopped);
            return Ok(passes);
        }
        let is_here = |peer: &Option<Destination>, function: &String| {
            *peer == self.peer && *function == call.function_id
        };
        let is_named = {
            let mut fails = state.entries.iter();
            let mut waits = state.waits.iter();
            fails.any(|entry| is_here(&entry.peer, &entry.function))
                || waits.any(|wait| is_here(&wait.peer, &wait.function))
        };
        // A queue makes the call of an `enqueue`, later.
        if call.action_is("enqueue") || !is_named {
            return Ok(passes);
        }
        let place = (self.peer.clone(), call.function_id.to_string());
        let count = state.calls.entry(place.clone()).or_default();
        let number = *count;
        *count += 1;
        let waits = |wait: &CallWait| is_here(&wait.peer, &wait.function) && wait.after == number;
        if let Some(at) = state.waits.iter().position(waits) {
            state.taken.waited.insert(at);
            state.held.insert(at);
            state.kept.push(place.clone());
            drop(state);
            let kept = Kept {
                place,
                state: self.state.clone(),
                turn: self.turn.clone(),
            };
            self.turned();
            return Ok(Verdict::Wait { at, number, kept });
        }
        Ok(state.fail(&call, self.peer.as_ref(), number))
    }

    /// What becomes of the call number `number` of its function, after it waited.
    fn after_wait(&self, message: &[u8], number: u64) -> Result<Verdict, String> {
        let call: Call = serde_json::from_slice(message).map_err(|error| error.to_string())?;
        Ok(self.state().fail(&call, self.peer.as_ref(), number))
    }

    /// A call that waited when its connection closed. It is lost, and in the record.
    fn lose(&self, message: &[u8]) {
        if let Ok(call) = serde_json::from_slice::<Call>(message) {
            let stopped = call.stopped(self.peer.as_ref());
            self.state().taken.stopped.push(stopped);
        }
    }
}

impl State {
    /// The call number `number` of its function goes on, or an entry makes it fail.
    fn fail(&mut self, call: &Call, peer: Option<&Destination>, number: u64) -> Verdict {
        let stops = |entry: &CallFail| {
            entry.peer.as_ref() == peer && entry.function == call.function_id && entry.stops(number)
        };
        let Some(at) = self.entries.iter().position(stops) else {
            return Verdict::Pass;
        };
        let stopped = call.stopped(peer);
        self.taken.happened.insert(at);
        let CallError::Answer { code, message } = &self.entries[at].error else {
            self.taken.restarts += 1;
            // Later than the one before, also when the clock of the host goes back.
            let before = self.started_at_ms.map_or(0, |before| before + 1);
            self.started_at_ms = Some(stopped.at_ms.max(before));
            self.taken.stopped.push(stopped);
            return Verdict::Restart;
        };
        let id = call.invocation_id.as_ref().filter(|_| call.waits());
        let answer = id.map(|id| {
            json!({
                "type": "invocationresult",
                "invocation_id": id,
                "function_id": call.function_id,
                "error": { "code": code, "message": message },
            })
            .to_string()
        });
        self.taken.stopped.push(stopped);
        Verdict::Answer(answer)
    }
}

/// `invokefunction`, as the engine reads it.
#[derive(Deserialize)]
struct Call<'a> {
    #[serde(borrow)]
    function_id: Cow<'a, str>,
    #[serde(default)]
    invocation_id: Option<Value>,
    #[serde(default)]
    data: Value,
    #[serde(borrow, default)]
    namespace: Option<Cow<'a, str>>,
    #[serde(default)]
    action: Option<Value>,
    #[serde(default)]
    caller: Option<CalledBy>,
    #[serde(default)]
    activation: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct CalledBy {
    #[serde(default)]
    function_id: Option<String>,
}

impl Call<'_> {
    /// `peer`: the one of the engine that it was for.
    fn stopped(&self, peer: Option<&Destination>) -> Stopped {
        let id = self.invocation_id.as_ref().filter(|_| self.waits());
        Stopped {
            peer: peer.cloned(),
            at_ms: now_ms(),
            function_id: self.function_id.to_string(),
            namespace: self.namespace.as_deref().map(String::from),
            payload: self.data.clone(),
            caller_function: self
                .caller
                .as_ref()
                .and_then(|caller| caller.function_id.clone()),
            invocation_id: id.map(|id| id.as_str().map_or_else(|| id.to_string(), str::to_string)),
        }
    }

    fn waits(&self) -> bool {
        !self.action_is("void")
    }

    fn action_is(&self, name: &str) -> bool {
        let kind = self.action.as_ref().and_then(|action| action.get("type"));
        kind.and_then(Value::as_str) == Some(name)
    }
}

enum Verdict {
    Pass,
    /// It goes no further. The text is for the worker, when it waits for one.
    Answer(Option<String>),
    Restart,
    /// It stays here until the check lets it go: the place of its entry, and its number.
    Wait {
        at: usize,
        number: u64,
        kept: Kept,
    },
}

/// A call that waits.
struct Held {
    at: usize,
    number: u64,
    message: Message,
    kept: Kept,
}

/// One of [`State::kept`], until it is dropped: never with the lock of the state.
struct Kept {
    place: Place,
    state: Arc<Mutex<State>>,
    turn: Arc<watch::Sender<u64>>,
}

impl Drop for Kept {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        if let Some(at) = state.kept.iter().position(|place| *place == self.place) {
            state.kept.remove(at);
        }
        drop(state);
        self.turn.send_modify(|turn| *turn += 1);
    }
}

/// The engine of a peer, or of the check, for a text.
fn engine_of(peer: Option<&Destination>) -> String {
    match peer {
        None => "its engine".into(),
        Some(at) => format!("the engine of the `peer` {at}"),
    }
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_millis() as u64)
}

async fn accept(listener: TcpListener, shared: Arc<Shared>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let cut = shared.cut.subscribe();
                    connections.spawn(serve(stream, shared.clone(), cut));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

/// Passes one connection until one side ends it, or the check closes it.
async fn serve(worker: TcpStream, shared: Arc<Shared>, cut: watch::Receiver<u64>) {
    let Ok(engine) = TcpStream::connect(("127.0.0.1", shared.engine)).await else {
        return;
    };
    let _ = (worker.set_nodelay(true), engine.set_nodelay(true));
    let (from_worker, to_worker) = worker.into_split();
    let (from_engine, mut to_engine) = engine.into_split();
    let mut from_engine = BufReader::new(from_engine);
    let _ = pass(
        BufReader::new(from_worker),
        to_worker,
        &mut from_engine,
        &mut to_engine,
        &shared,
        cut,
    )
    .await;
    // The engine reads what came before the end: a reset could take it away.
    let _ = to_engine.shutdown().await;
    let mut nowhere = tokio::io::sink();
    let rest = tokio::io::copy(&mut from_engine, &mut nowhere);
    let _ = tokio::time::timeout(DRAIN, rest).await;
}

type ToWorker = tokio::sync::Mutex<OwnedWriteHalf>;
type ToEngine<'a> = tokio::sync::Mutex<&'a mut OwnedWriteHalf>;

/// The two ways of a connection, and its calls that wait.
struct Line<'a> {
    to_worker: ToWorker,
    to_engine: ToEngine<'a>,
    held: Mutex<Vec<Held>>,
    shared: &'a Shared,
}

async fn pass(
    mut from_worker: BufReader<OwnedReadHalf>,
    mut to_worker: OwnedWriteHalf,
    from_engine: &mut BufReader<OwnedReadHalf>,
    to_engine: &mut OwnedWriteHalf,
    shared: &Shared,
    mut cut: watch::Receiver<u64>,
) -> io::Result<()> {
    let heads = async {
        let Some(request) = head(&mut from_worker).await? else {
            return Ok(None);
        };
        to_engine.write_all(&request).await?;
        let Some(answer) = head(from_engine).await? else {
            return Ok(None);
        };
        to_worker.write_all(&answer).await?;
        io::Result::Ok(Some((request, answer)))
    };
    let heads = tokio::select! {
        heads = heads => heads?,
        _ = cut.changed() => None,
    };
    let Some((request, answer)) = heads else {
        return Ok(());
    };
    if !is_upgrade(&answer) {
        // The end of this request is the end of the connection: the next one would be read by
        // nobody.
        to_engine.shutdown().await?;
        let rest = async {
            tokio::io::copy(from_engine, &mut to_worker).await?;
            to_worker.shutdown().await
        };
        return tokio::time::timeout(DRAIN, rest).await.unwrap_or(Ok(()));
    }
    if carries_no_call(&request) {
        let to_the_engine = async {
            tokio::io::copy(&mut from_worker, to_engine).await?;
            to_engine.shutdown().await
        };
        let to_the_worker = async {
            tokio::io::copy(from_engine, &mut to_worker).await?;
            to_worker.shutdown().await
        };
        return tokio::select! {
            ended = async { tokio::try_join!(to_the_engine, to_the_worker) } => ended.map(drop),
            _ = cut.changed() => Ok(()),
        };
    }
    let line = Line {
        to_worker: ToWorker::new(to_worker),
        to_engine: ToEngine::new(to_engine),
        held: Mutex::default(),
        shared,
    };
    let ended = line.pass(&mut from_worker, from_engine, cut).await;
    for held in line.held() {
        shared.lose(held.message.text.as_deref().unwrap_or_default());
    }
    ended
}

impl Line<'_> {
    async fn pass(
        &self,
        from_worker: &mut BufReader<OwnedReadHalf>,
        from_engine: &mut BufReader<OwnedReadHalf>,
        mut cut: watch::Receiver<u64>,
    ) -> io::Result<()> {
        let is_closed = cut.clone();
        let asks = self.asks(from_worker, &is_closed);
        let go_on = self.go_on(self.shared.turn.subscribe());
        tokio::pin!(asks, go_on);
        tokio::select! {
            ended = &mut asks => return ended,
            ended = &mut go_on => return ended,
            ended = answers(from_engine, &self.to_worker, self.shared) => return ended,
            _ = cut.changed() => {}
        }
        // What the worker sends until it sees the end is lost, and in the record. A call that is on
        // its way after its wait goes on.
        self.to_worker.lock().await.shutdown().await?;
        let last = async {
            tokio::select! {
                ended = asks => ended,
                ended = go_on => ended,
            }
        };
        tokio::time::timeout(LAST, last).await.unwrap_or(Ok(()))
    }

    /// Takes the calls that wait no more: with the end of the connection, all.
    fn held(&self) -> Vec<Held> {
        std::mem::take(&mut *lock(&self.held))
    }

    /// Sends each call that waited, when the check lets it go. It ends only with an error.
    async fn go_on(&self, mut turn: watch::Receiver<u64>) -> io::Result<()> {
        loop {
            // The sender is in `shared`.
            let _ = turn.changed().await;
            let free = {
                let state = self.shared.state();
                let mut held = lock(&self.held);
                let (still, free) = held
                    .drain(..)
                    .partition::<Vec<Held>, _>(|one| state.held.contains(&one.at));
                *held = still;
                free
            };
            for one in free {
                let text = one.message.text.as_deref().unwrap_or_default();
                let verdict = self.shared.after_wait(text, one.number);
                let verdict = verdict.map_err(|why| self.shared.cannot_read(&why))?;
                self.act(verdict, one.message).await?;
                drop(one.kept);
            }
        }
    }

    async fn act(&self, verdict: Verdict, message: Message) -> io::Result<()> {
        match verdict {
            Verdict::Pass => message.write(&mut **self.to_engine.lock().await).await?,
            Verdict::Answer(None) => {}
            Verdict::Answer(Some(text)) => {
                let frame = Frame::text(&text, None);
                self.to_worker.lock().await.write_all(&frame.raw).await?;
            }
            Verdict::Restart => self.shared.close_all(),
            Verdict::Wait { at, number, kept } => lock(&self.held).push(Held {
                at,
                number,
                message,
                kept,
            }),
        }
        Ok(())
    }

    /// The messages of the worker.
    async fn asks(
        &self,
        from_worker: &mut BufReader<OwnedReadHalf>,
        cut: &watch::Receiver<u64>,
    ) -> io::Result<()> {
        let shared = self.shared;
        while let Some(message) = read_message(from_worker, shared).await? {
            // No change is an error here only when the relay is gone.
            let is_closed = cut.has_changed().unwrap_or(true);
            let verdict = match &message.text {
                Some(text) => shared
                    .verdict(text, is_closed)
                    .map_err(|why| shared.cannot_read(&why))?,
                None if is_closed => Verdict::Answer(None),
                None => Verdict::Pass,
            };
            self.act(verdict, message).await?;
        }
        Ok(())
    }
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The messages of the engine.
async fn answers(
    from_engine: &mut BufReader<OwnedReadHalf>,
    to_worker: &ToWorker,
    shared: &Shared,
) -> io::Result<()> {
    while let Some(mut message) = read_message(from_engine, shared).await? {
        let started = shared.state().started_at_ms;
        let started = started.filter(|_| shared.peer.is_none());
        if let (Some(started), Some(text)) = (started, &message.text)
            && message.frames[0].starts_text()
            && let Some(text) = with_start(text, started)
        {
            message.frames = vec![Frame::text(&text, None)];
        }
        message.write(&mut *to_worker.lock().await).await?;
    }
    Ok(())
}

/// The frames of a message in their order, with each control frame that came between them. Or one
/// control frame.
struct Message {
    frames: Vec<Frame>,
    /// The payload of a text message, and of a binary one that can be JSON: the engine reads both.
    text: Option<Vec<u8>>,
}

impl Message {
    async fn write(&self, to: &mut OwnedWriteHalf) -> io::Result<()> {
        for frame in &self.frames {
            to.write_all(&frame.raw).await?;
        }
        Ok(())
    }
}

async fn read_message(
    from: &mut (impl AsyncRead + Unpin),
    shared: &Shared,
) -> io::Result<Option<Message>> {
    let mut frames: Vec<Frame> = Vec::new();
    let mut text: Option<Vec<u8>> = None;
    let mut length = 0;
    loop {
        let frame = match Frame::read(from).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Err(shared.cannot_read(&error.to_string()));
            }
            // The end of the connection.
            Err(error) => return Err(error),
        };
        length += frame.raw.len();
        if frame.is_control() {
            frames.push(frame);
            if frames.len() == 1 {
                return Ok(Some(Message { frames, text }));
            }
            continue;
        }
        let is_first = frames.is_empty();
        if frame.is_extended() || is_first == frame.goes_on() || length > MESSAGE_MAX {
            return Err(shared.cannot_read("a message in frames that it does not know"));
        }
        if is_first {
            text = Some(Vec::new());
        }
        if let Some(text) = &mut text {
            frame.add_to(text);
        }
        let is_last = frame.is_last();
        frames.push(frame);
        if is_last {
            let is_text = frames.iter().any(Frame::starts_text);
            let text = text.filter(|text| is_text || can_be_json(text));
            return Ok(Some(Message { frames, text }));
        }
    }
}

/// Whether a binary message can be one of the protocol. Telemetry has a prefix of letters, and the
/// engine records what is no JSON as a message that it cannot read.
fn can_be_json(message: &[u8]) -> bool {
    let first = message.iter().find(|byte| !byte.is_ascii_whitespace());
    matches!(first, Some(b'{' | b'['))
}

/// The head of a request or of an answer, with its empty line. None: the connection ended.
async fn head(from: &mut BufReader<OwnedReadHalf>) -> io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    let mut from = from.take(HEAD_MAX);
    loop {
        let line = from.read_until(b'\n', &mut head).await?;
        if line == 0 {
            return Ok(None);
        }
        if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            return Ok(Some(head));
        }
    }
}

fn is_upgrade(answer: &[u8]) -> bool {
    answer.split(|byte| *byte == b' ').nth(1) == Some(b"101")
}

/// The frames of each other path are read: also of one that the engine reads as the one of a
/// worker, and this relay does not.
fn carries_no_call(request: &[u8]) -> bool {
    let target = request.split(|byte| *byte == b' ').nth(1);
    let path = target.and_then(|target| target.split(|byte| *byte == b'?').next());
    path.is_some_and(|path| {
        path == NO_CALLS[0].as_bytes() || path.starts_with(NO_CALLS[1].as_bytes())
    })
}

/// The answer `text` with `started` as the start of each worker of the engine itself, and each
/// other byte as it was. None: it is another message.
fn with_start(text: &[u8], started: u64) -> Option<String> {
    #[derive(Deserialize)]
    struct Answer<'a> {
        #[serde(borrow)]
        function_id: Cow<'a, str>,
        #[serde(borrow)]
        result: Rows<'a>,
    }
    #[derive(Deserialize)]
    struct Rows<'a> {
        #[serde(borrow)]
        workers: Vec<Row<'a>>,
    }
    #[derive(Deserialize)]
    struct Row<'a> {
        #[serde(borrow, default)]
        runtime: Option<Cow<'a, str>>,
        #[serde(borrow, default)]
        connected_at_ms: Option<&'a RawValue>,
    }
    let text = std::str::from_utf8(text).ok()?;
    let answer: Answer = serde_json::from_str(text).ok()?;
    if answer.function_id != WORKERS {
        return None;
    }
    let of_engine = |row: &Row| row.runtime.as_deref() == Some("engine");
    let rows = answer.result.workers.iter().filter(|row| of_engine(row));
    let mut out = String::with_capacity(text.len() + 32);
    let mut rest = 0;
    for at in rows.filter_map(|row| row.connected_at_ms) {
        // A part of `text` itself.
        let start = at.get().as_ptr() as usize - text.as_ptr() as usize;
        out.push_str(&text[rest..start]);
        out.push_str(&started.to_string());
        rest = start + at.get().len();
    }
    out.push_str(&text[rest..]);
    Some(out)
}

#[cfg(test)]
mod tests;
