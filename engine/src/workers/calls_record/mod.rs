// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `iii-calls-record`: the record of what workers do through the engine, and
//! mocks that answer a call in place of a function.
//!
//! A tester lists this worker in the config of an engine of its own. An
//! engine that does not list it records nothing and has no mocks, so on it no
//! worker can answer a call in place of another.
//!
//! - `engine::calls::set` replaces the list of mocks.
//! - `engine::calls::events` reads the record: each function a worker
//!   registers or releases, each observer it makes, each call a worker makes
//!   and whether the engine refused it as a call of a private function or
//!   through an observer, each call the engine makes for an observer or by
//!   itself, and each registration the engine refuses. On the engine of an
//!   `fx::check`, also each call that is closed to its workers, and each
//!   message of theirs that has no other event ([`SentMessage::of`]).

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use dashmap::DashMap;
use function_macros::{function, service};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    engine::{Engine, EngineTrait, Handler, InvocationKind, RegisterFunctionRequest},
    function::{FunctionResult, FunctionsRegistry},
    fx::seal::check::kept,
    observer::lifecycle::Observing,
    protocol::{ErrorBody, Message},
    worker_connections::{WorkerConnection, WorkerConnectionRegistry},
    workers::traits::Worker,
};

/// The prefix of this worker's functions. Their calls are neither recorded
/// nor mocked, so reading the record does not change it.
pub const OWN_PREFIX: &str = "engine::calls::";

/// The most events the engine keeps. A new event past it pushes out the
/// oldest.
pub const MAX_EVENTS: usize = 50_000;

/// The most bytes of events in one reply of `engine::calls::events`, half the
/// smallest frame a worker receives. A reply has at least one event.
pub const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;

// ---------------------------------------------------------------------------
// The record
// ---------------------------------------------------------------------------

/// One thing a worker did through the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum CallEvent {
    /// A worker registered a function.
    Register(Registered),
    /// A worker has a function no more: it took it away, or its connection ended.
    Release(Released),
    /// A worker made an observer.
    Observe(Observed),
    /// A worker called a function, or a call through an observer goes to its target.
    Call(Call),
    /// A worker sent a call through an observer, or something for which the engine calls a
    /// function. The `call`, `made` or `denied` event with the same `attempt` says what came of it.
    Attempt(Attempt),
    /// The engine refused a call through an observer, or did not make the call.
    Denied(Denied),
    /// The engine itself called a function of a worker, or one that nobody has.
    Made(Made),
    /// The engine called the target of an observer.
    Deliver(Delivered),
    /// The engine refused a call of a private function: no function got it.
    Unrouted(Unrouted),
    /// The engine refused a registration of a worker.
    Rejected(Rejected),
    /// The engine of an `fx::check` refused something that a worker may not do.
    Refused(Refused),
    /// A worker of an `fx::check` sent a message that can have no other event.
    Sent(Sent),
}

/// How the engine of an `fx::check` knows who a connection is. Without it, the connection only
/// says so: on another engine, or a path into the check that nobody closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Proof {
    /// The token of one worker of the check. The name is the token's.
    RunToken,
    /// The token of the check's own client and adapter.
    CheckToken,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Registered {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub namespace: String,
    pub function_id: String,
    /// The name of the worker, or the id of its connection before it has one.
    pub worker: String,
    /// The registering connection, independent of its reusable name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<Proof>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Released {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub namespace: String,
    pub function_id: String,
    /// The worker that had it, as in [`Registered::worker`].
    pub worker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<Proof>,
}

/// Who has a function at the time of an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Host {
    Engine,
    /// The name of the worker, as in [`Registered::worker`].
    Worker(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Observed {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The id of the observer.
    pub observer: String,
    pub worker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<Proof>,
    /// The namespace of the observed function.
    pub namespace: String,
    /// The observed function.
    pub function_id: String,
    pub target_namespace: String,
    pub target_function_id: String,
    /// Who has the target. Absent: nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_host: Option<Host>,
}

/// The worker that made an observer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ObservingWorker {
    pub worker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<Proof>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Delivered {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The namespace of the observer's target.
    pub namespace: String,
    /// The observer's target.
    pub function_id: String,
    /// Who has the target. Absent: nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<Host>,
    /// The id of the observer.
    pub observer: String,
    pub observing: ObservingWorker,
    /// The observed function.
    pub source_function_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Call {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The namespace of the function called.
    pub namespace: String,
    /// The function called. Through an observer: the observer's target.
    pub function_id: String,
    /// Who has the function called. Absent: nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<Host>,
    // On the engine of a check, only what `names_of` keeps.
    pub payload: Value,
    /// The id the caller gave the call. Absent on a call nobody waits for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    pub caller: Caller,
    /// The id of the observer, for a call through an observer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observer: Option<String>,
    /// For a call through an observer: the worker that made it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observing: Option<ObservingWorker>,
    /// For a call through an observer: the `attempt` event of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
    /// The place in the list of `engine::calls::set` of the mock that
    /// answered the call. Absent: no mock answered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mock: Option<usize>,
}

/// Who made a call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Caller {
    /// The name of the worker, from its connection, or the id of the
    /// connection before the worker has a name. With `proof: run-token`, the
    /// name that the token has.
    pub worker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<Proof>,
    /// The function whose handler made the call, as the worker's SDK says.
    /// Through an observer: the observed function. Absent on a call made
    /// outside a handler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_id: Option<String>,
    /// The invocation whose handler made the call, as the worker's SDK says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
}

/// The engine writes it when it reads the message, before it looks for the observer or the
/// function. So a worker cannot send one that the record does not have, whatever it sends next.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Attempt {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The number of the attempt, which the engine gives.
    pub attempt: u64,
    /// The id of the observer, as the message has it. Maybe no observer has it. Absent: the
    /// engine makes the call, and `why` says for what.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<Why>,
    /// `function_id` is the word of the worker's SDK here.
    pub caller: Caller,
}

/// Written at the place that refuses. An attempt with no `call`, `made` or `denied` event is one
/// that the engine did not decide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Denied {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub attempt: u64,
    /// The code of the refusal, such as `OBSERVER_NOT_ACTIVE`.
    pub code: String,
}

/// Why the engine itself calls a function.
///
/// In a check only [`Why::Enqueue`] reaches a function of a worker. Its engine has no other
/// worker than `iii-worker-manager` with no `rbac` and no middleware, `iii-calls-record` and the
/// sandbox router (`engine_spec` of `iii-compose`), its sealed listener has no hook and no
/// middleware (`sealed_config`), and it refuses `sandbox::*` to the workers. The rest is for the
/// day when that changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Why {
    /// A call with the action `enqueue`: the engine calls the queue provider.
    Enqueue,
    /// A call that goes to the middleware of its listener.
    Middleware,
    /// The hook of a listener for the registration of a function.
    RegisterHook,
    /// The hook of a listener for the registration of an observer.
    ObserveHook,
    /// A `sandbox::*` function goes to its adapter.
    Sandbox,
    /// A `stream::*` function goes to the one of a worker for that stream.
    Stream,
    /// A worker of the engine calls it for no known worker, such as an alert.
    Unknown,
}

/// Why the engine itself calls a function, and for whom. Each such call must have one: a call
/// with no row in the record is one that a check cannot see. It is not `Default` and not an
/// `Option`, so the compiler asks a new call for it.
///
/// - A worker's message is the cause: [`Engine::cause_of_message`].
/// - The call of an engine function that runs now is: [`Engine::cause_of_invocation`].
/// - Nobody is known: [`Cause::unknown`]. In a check it lowers each function.
#[derive(Debug)]
#[must_use]
pub struct Cause {
    pub(crate) why: Why,
    pub(crate) caller: Option<Caller>,
    pub(crate) attempt: Option<u64>,
}

impl Cause {
    pub fn unknown() -> Self {
        Self {
            why: Why::Unknown,
            caller: None,
            attempt: None,
        }
    }
}

/// Written where the engine routes the call, before the function gets it, also when nobody has
/// the function or the engine refuses the call there. A call of a function that the engine hosts
/// has the event only when it has an `attempt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Made {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub namespace: String,
    pub function_id: String,
    /// Who has the function. Absent: nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<Host>,
    pub why: Why,
    /// For whom the engine calls it. Absent: the engine does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<Caller>,
    /// The `attempt` event of it. Absent: no message is the cause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
}

/// A call that a worker sent, of a private function that it does not host. The `call` event of it
/// comes first, and the answer after this. A `FORBIDDEN` that a function answers has no such event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Unrouted {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub namespace: String,
    pub function_id: String,
    /// As the `call` event has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    /// The caller, as `caller` of the `call` event.
    pub worker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<Proof>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Rejected {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub namespace: String,
    /// The worker name the refusal is about, or else the name of the worker
    /// of the connection.
    pub worker: String,
    /// The function, when the engine refused one function.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_id: Option<String>,
    /// The code of `RegistrationRejected`, such as `WORKER_NAMESPACE_CONFLICT`.
    pub code: String,
}

/// What the engine of an `fx::check` refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum RefusedAction {
    /// A call of a function that is closed to the workers of a check.
    Call,
    /// An observer of such a function, or with one as its target.
    Observe,
    /// The registration of an id of the operator, the engine or the adapter.
    Register,
    /// The registration of an HTTP function.
    RegisterHttp,
    /// The name of another worker of the check.
    Name,
    /// A namespace that is not the one of the check.
    Namespace,
    /// A connection with no token of the check.
    Connect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Refused {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub action: RefusedAction,
    /// The worker, by its token. Absent for `connect`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    pub namespace: String,
    /// The function; for `name`, the name. Absent for `connect` and `namespace`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_id: Option<String>,
    /// The function whose handler made the call, as the worker's SDK says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_function_id: Option<String>,
    /// The `id` in the payload of a call: the entry of a configuration call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// Written when the engine reads the message, whatever it does with it then.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Sent {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The worker, by its token.
    pub worker: String,
    pub message: SentMessage,
    /// The call that an `invocationresult` answers, also one that is too large.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
}

/// The `type` of the message, or what came in its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SentMessage {
    RegisterFunction,
    UnregisterFunction,
    RegisterService,
    Observe,
    Unobserve,
    InvocationsObserved,
    /// The answer to a call.
    InvocationResult,
    /// The answer to an observer of another worker.
    ObserverAck,
    /// The end of the connection.
    Close,
    /// Too large, or not a message of the protocol.
    Unreadable,
}

impl SentMessage {
    /// What the record of a check says of a message. `None`: it shows no use of the engine by the
    /// worker, or another event does. It names each message, so a new one needs its place here.
    pub(crate) fn of(message: &Message) -> Option<Self> {
        match message {
            Message::RegisterFunction { .. } => Some(Self::RegisterFunction),
            Message::UnregisterFunction { .. } => Some(Self::UnregisterFunction),
            Message::RegisterService { .. } => Some(Self::RegisterService),
            Message::Observe { .. } => Some(Self::Observe),
            Message::Unobserve { .. } => Some(Self::Unobserve),
            Message::InvocationsObserved { .. } => Some(Self::InvocationsObserved),
            Message::InvocationResult { .. } => Some(Self::InvocationResult),
            Message::ObserverAck { .. } => Some(Self::ObserverAck),
            // Always a `call`, an `attempt` or a `refused` event.
            Message::InvokeFunction { .. } => None,
            // The SDK sends them with no act of the worker: to keep the connection, its counts on
            // a timer, and the first message of a new connection.
            Message::Ping
            | Message::Pong
            | Message::LocalInvocationStats { .. }
            | Message::Reattach { .. } => None,
            // Only the engine sends them. From a worker, it reads them and does nothing.
            Message::WorkerRegistered { .. }
            | Message::RegistrationRejected { .. }
            | Message::ObserveResult { .. }
            | Message::ObserverStateChanged { .. }
            | Message::FunctionRegistered { .. }
            | Message::ObserverAdded { .. }
            | Message::ObserverRemoved { .. } => None,
        }
    }
}

/// The payload of a call of it can have the secret of the seal control.
pub(crate) fn has_secrets(function_id: &str) -> bool {
    iii_sandbox_contract::SEAL_CONTROL_FUNCTIONS.contains(&function_id)
}

/// How the engine knows whose connection `worker` is. `None`: by its own word only.
pub(crate) fn proof_of(worker: &WorkerConnection) -> Option<Proof> {
    if worker.fx_seal.is_some() {
        Some(Proof::RunToken)
    } else {
        worker.fx_check_client.then_some(Proof::CheckToken)
    }
}

/// The name of a connection's worker, or the connection's id before the worker has a name. A
/// run token names its worker, whatever the connection says.
pub(crate) fn worker_label(
    workers: &WorkerConnectionRegistry,
    worker: &WorkerConnection,
) -> String {
    if let Some(bond) = &worker.fx_seal {
        return bond.worker.clone();
    }
    workers
        .get_worker_name(&worker.id)
        .unwrap_or_else(|| worker.id.to_string())
}

/// Who has a function now.
pub(crate) fn host_of(
    functions: &FunctionsRegistry,
    owners: &DashMap<(String, String), (Uuid, InvocationKind)>,
    workers: &WorkerConnectionRegistry,
    namespace: &str,
    function_id: &str,
) -> Option<Host> {
    let owner = owners
        .get(&(namespace.to_owned(), function_id.to_owned()))
        .map(|owner| owner.0);
    match owner {
        Some(owner) => Some(Host::Worker(workers.get_worker(&owner).map_or_else(
            || owner.to_string(),
            |worker| worker_label(workers, &worker),
        ))),
        None => functions
            .get_handler(namespace, function_id)
            .map(|_| Host::Engine),
    }
}

/// The worker that made an observer. Its session outlives its connection.
pub(crate) fn observing_worker(
    workers: &WorkerConnectionRegistry,
    observing: &Observing,
) -> ObservingWorker {
    if let Some(bond) = observing
        .session
        .as_ref()
        .and_then(|session| session.fx_seal.as_ref())
    {
        return ObservingWorker {
            worker: bond.worker.clone(),
            proof: Some(Proof::RunToken),
        };
    }
    ObservingWorker {
        worker: observing
            .worker_name
            .as_deref()
            .map_or_else(|| observing.connection.to_string(), str::to_string),
        proof: workers
            .get_worker(&observing.connection)
            .as_ref()
            .and_then(proof_of),
    }
}

// ---------------------------------------------------------------------------
// The mocks
// ---------------------------------------------------------------------------

/// A mock: the engine answers a call of `function_id` with `response`, and
/// no function gets the call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallMock {
    pub function_id: String,
    /// The calls the mock answers. Absent: every call of the function.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<MockRequest>,
    pub response: MockResponse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MockRequest {
    /// The call's payload has each key of this object at the same path, with
    /// the same value; a nested object matches the same way, and the payload
    /// can have more keys. A value that is not an object must be equal.
    /// Absent: any payload.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub payload: Option<Value>,
}

/// A key that is there is `Some`, also with `null`: a `null` matcher
/// matches only a `null` payload.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// What the caller gets: `{ "result": ... }` or `{ "error": { code, message } }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum MockResponse {
    Result(Value),
    Error(MockError),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MockError {
    pub code: String,
    pub message: String,
}

impl MockResponse {
    /// The `result` and `error` of the `InvocationResult` that answers the call.
    pub fn into_parts(self) -> (Option<Value>, Option<ErrorBody>) {
        match self {
            MockResponse::Result(result) => (Some(result), None),
            MockResponse::Error(error) => (None, Some(ErrorBody::new(error.code, error.message))),
        }
    }
}

/// True when `value` has what `want` has: each key of an object, at any
/// depth, and every other value as it is.
fn contains(value: &Value, want: &Value) -> bool {
    match (value, want) {
        (Value::Object(value), Value::Object(want)) => want
            .iter()
            .all(|(key, want)| value.get(key).is_some_and(|value| contains(value, want))),
        _ => value == want,
    }
}

// ---------------------------------------------------------------------------
// What the engine keeps
// ---------------------------------------------------------------------------

/// The record and the mocks. The engine holds one; it records and answers
/// with mocks only while an `iii-calls-record` worker runs.
#[derive(Default)]
pub struct CallRecord {
    /// The `iii-calls-record` workers that run.
    running: AtomicUsize,
    /// The run: it goes up when the last worker stops, so an event of one
    /// run is not kept in the next.
    run: AtomicU64,
    /// The number of the last [`Attempt`].
    attempts: AtomicU64,
    /// It keeps only the names in a payload: see [`names_of`].
    names_only: AtomicBool,
    inner: Mutex<Inner>,
}

/// What a check reads of a payload: the entry, the function and the namespace that it names, each one
/// as a text, a long one as in [`kept`]. A namespace that is no text is its JSON.
fn names_of(payload: &Value) -> Value {
    let text = |key: &str| payload.get(key).and_then(Value::as_str).map(kept);
    let namespace = payload.get("namespace").filter(|value| !value.is_null());
    let namespace = namespace.map(|value| match value {
        Value::String(name) => kept(name),
        _ => kept(&value.to_string()),
    });
    let names = [
        ("id", text("id")),
        ("function_id", text("function_id")),
        ("namespace", namespace),
    ];
    let names = names
        .into_iter()
        .filter_map(|(key, name)| Some((key.to_string(), Value::String(name?))));
    Value::Object(names.collect())
}

#[derive(Default)]
struct Inner {
    /// The kept events, oldest first. The last has the number `last`.
    events: VecDeque<CallEvent>,
    /// The number of the last event so far. Events are numbered from 1.
    last: u64,
    mocks: Vec<CallMock>,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

impl CallRecord {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// True while an `iii-calls-record` worker runs.
    pub fn is_on(&self) -> bool {
        self.running.load(Ordering::Acquire) > 0
    }

    fn start(&self) {
        self.running.fetch_add(1, Ordering::AcqRel);
    }

    /// The record is on, with no worker of it.
    #[cfg(test)]
    pub(crate) fn turn_on(&self) {
        self.start();
    }

    /// The last worker to stop drops the record and the mocks.
    fn stop(&self) {
        let mut was = self.running.load(Ordering::Acquire);
        loop {
            if was == 0 {
                return;
            }
            match self.running.compare_exchange_weak(
                was,
                was - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(now) => was = now,
            }
        }
        if was == 1 {
            let mut inner = self.inner();
            inner.events.clear();
            inner.mocks.clear();
            self.run.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Records a call through `observer` that a worker sent, or one that the engine makes for it
    /// (`why`), and gives its number. `None` when the record is off.
    pub fn attempt(
        &self,
        observer: Option<&str>,
        why: Option<Why>,
        caller: impl FnOnce() -> Caller,
    ) -> Option<u64> {
        if !self.is_on() {
            return None;
        }
        let attempt = self.attempts.fetch_add(1, Ordering::Relaxed) + 1;
        self.record(CallEvent::Attempt(Attempt {
            at_ms: now_ms(),
            attempt,
            observer: observer.map(str::to_string),
            why,
            caller: caller(),
        }));
        Some(attempt)
    }

    /// Records that the engine refused the call of `attempt`.
    pub fn denied(&self, attempt: Option<u64>, code: &str) {
        if let Some(attempt) = attempt {
            self.record(CallEvent::Denied(Denied {
                at_ms: now_ms(),
                attempt,
                code: code.to_string(),
            }));
        }
    }

    /// For the engine of a check: no payload is in the record, only the names in it.
    pub(crate) fn keep_names_only(&self) {
        self.names_only.store(true, Ordering::Release);
    }

    /// Adds an event, when the record is on.
    pub fn record(&self, mut event: CallEvent) {
        let Some(run) = self.run() else { return };
        if let CallEvent::Call(call) = &mut event
            && self.names_only.load(Ordering::Acquire)
        {
            call.payload = names_of(&call.payload);
        }
        self.append(run, event);
    }

    /// The run an event belongs to, or `None` when the record is off. The
    /// run is read before `is_on`: a stop after this changes it.
    fn run(&self) -> Option<u64> {
        let run = self.run.load(Ordering::Acquire);
        self.is_on().then_some(run)
    }

    /// Adds an event of `run`, unless the last worker stopped since: the
    /// stop clears and changes the run under the same lock.
    fn append(&self, run: u64, event: CallEvent) {
        let mut inner = self.inner();
        if !self.is_on() || self.run.load(Ordering::Acquire) != run {
            return;
        }
        inner.last += 1;
        if inner.events.len() == MAX_EVENTS {
            inner.events.pop_front();
        }
        inner.events.push_back(event);
    }

    /// The events after `after`, up to [`MAX_PAGE_BYTES`], and how many of
    /// them the engine did not keep.
    pub fn events(&self, after: u64) -> CallsEventsResult {
        let inner = self.inner();
        let first = inner.last + 1 - inner.events.len() as u64;
        let skip = after
            .saturating_sub(first - 1)
            .min(inner.events.len() as u64);
        // Only the page is copied: the size is measured, not cloned.
        let (mut bytes, mut events) = (0, Vec::new());
        for event in inner.events.iter().skip(skip as usize) {
            bytes += json_len(event) + 1;
            if bytes > MAX_PAGE_BYTES && !events.is_empty() {
                break;
            }
            events.push(event.clone());
        }
        CallsEventsResult {
            next: first - 1 + skip + events.len() as u64,
            events,
            dropped: (first - 1).saturating_sub(after),
        }
    }

    /// Replaces the mocks.
    pub fn set_mocks(&self, mocks: Vec<CallMock>) {
        self.inner().mocks = mocks;
    }

    pub fn mocks(&self) -> Vec<CallMock> {
        self.inner().mocks.clone()
    }

    /// The first mock for a call of `function_id` with `payload`, with its
    /// place in the list. `None` when the record is off.
    pub fn mock_for(&self, function_id: &str, payload: &Value) -> Option<(usize, MockResponse)> {
        if !self.is_on() {
            return None;
        }
        self.inner()
            .mocks
            .iter()
            .enumerate()
            .find(|(_, mock)| {
                mock.function_id == function_id
                    && mock
                        .request
                        .as_ref()
                        .and_then(|request| request.payload.as_ref())
                        .is_none_or(|want| contains(payload, want))
            })
            .map(|(index, mock)| (index, mock.response.clone()))
    }
}

// ---------------------------------------------------------------------------
// The functions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallsSetInput {
    /// The mocks, in the order the engine tries them. They replace the list
    /// before; an empty list removes every mock.
    #[serde(default)]
    pub mocks: Vec<CallMock>,
    /// Stamped by the engine on a call from a worker.
    #[serde(rename = "_caller_worker_id", default)]
    #[schemars(skip)]
    pub caller_worker_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CallsSetResult {
    /// The mocks now in force.
    pub mocks: Vec<CallMock>,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallsEventsInput {
    /// The `next` of the previous reply: only the events after it come back.
    /// `0`, the default, gives them all.
    #[serde(default)]
    pub after: u64,
    /// Stamped by the engine on a call from a worker.
    #[serde(rename = "_caller_worker_id", default)]
    #[schemars(skip)]
    pub caller_worker_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct CallsEventsResult {
    /// In the order the engine saw them.
    pub events: Vec<CallEvent>,
    /// The number of the last event in this reply; pass it as `after` to read
    /// what comes later. Events are numbered from 1.
    pub next: u64,
    /// Events after `after` that the engine did not keep: it keeps the last
    /// 50,000. A check that must see every event fails when this is not 0.
    #[serde(skip_serializing_if = "is_zero")]
    pub dropped: u64,
}

/// The length of an event's JSON, without the JSON.
fn json_len(event: &CallEvent) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, event);
    count.0
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Clone)]
pub struct CallsRecordWorker {
    engine: Arc<Engine>,
}

#[async_trait::async_trait]
impl Worker for CallsRecordWorker {
    fn name(&self) -> &'static str {
        "CallsRecordWorker"
    }

    async fn create(
        engine: Arc<Engine>,
        _config: Option<Value>,
    ) -> anyhow::Result<Box<dyn Worker>> {
        Ok(Box::new(CallsRecordWorker { engine }))
    }

    fn register_functions(&self, engine: Arc<Engine>) {
        self.register_functions(engine);
    }

    async fn initialize(&self) -> anyhow::Result<()> {
        self.engine.calls.start();
        tracing::warn!(
            "iii-calls-record runs: the engine records the calls of every worker, and a mock of \
             engine::calls::set answers a call in place of its function"
        );
        Ok(())
    }

    async fn destroy(&self) -> anyhow::Result<()> {
        self.engine.calls.stop();
        Ok(())
    }
}

#[service(name = "calls")]
impl CallsRecordWorker {
    #[function(
        id = "engine::calls::set",
        description = "Replace the mocks: the engine answers a call that a mock names, and no function gets it. Only while iii-calls-record runs."
    )]
    pub async fn calls_set(
        &self,
        input: CallsSetInput,
    ) -> FunctionResult<CallsSetResult, ErrorBody> {
        self.engine.calls.set_mocks(input.mocks);
        FunctionResult::Success(CallsSetResult {
            mocks: self.engine.calls.mocks(),
        })
    }

    #[function(
        id = "engine::calls::events",
        description = "Read the record: the functions workers register, the calls they make, and the registrations the engine refuses. Only while iii-calls-record runs."
    )]
    pub async fn calls_events(
        &self,
        input: CallsEventsInput,
    ) -> FunctionResult<CallsEventsResult, ErrorBody> {
        FunctionResult::Success(self.engine.calls.events(input.after))
    }
}

crate::register_worker!(
    "iii-calls-record",
    CallsRecordWorker,
    description = "Records the calls of every worker and answers calls with mocks (engine::calls::*), for a test engine."
);

#[cfg(test)]
mod tests;
