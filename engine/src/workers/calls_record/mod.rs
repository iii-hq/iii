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
//!   registers, each call a worker makes, and each registration the engine
//!   refuses.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use function_macros::{function, service};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    engine::{Engine, EngineTrait, Handler, RegisterFunctionRequest},
    function::FunctionResult,
    protocol::ErrorBody,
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
    /// A worker called a function, or called through an observer.
    Call(Call),
    /// The engine refused a registration of a worker.
    Rejected(Rejected),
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Call {
    /// Milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The namespace of the function called.
    pub namespace: String,
    /// The function called. Through an observer: the observer's target.
    pub function_id: String,
    pub payload: Value,
    /// The id the caller gave the call. Absent on a call nobody waits for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    pub caller: Caller,
    /// The id of the observer, for a call through an observer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observer: Option<String>,
    /// The place in the list of `engine::calls::set` of the mock that
    /// answered the call. Absent: no mock answered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mock: Option<usize>,
}

/// Who made a call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Caller {
    /// The name of the worker, from its connection, or the id of the
    /// connection before the worker has a name.
    pub worker: String,
    /// The function whose handler made the call, as the worker's SDK says.
    /// Through an observer: the observed function. Absent on a call made
    /// outside a handler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_id: Option<String>,
    /// The invocation whose handler made the call, as the worker's SDK says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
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
    inner: Mutex<Inner>,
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

    /// Adds an event, when the record is on.
    pub fn record(&self, event: CallEvent) {
        if let Some(run) = self.run() {
            self.append(run, event);
        }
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
