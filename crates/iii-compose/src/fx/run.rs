// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The run of the cases of a worker, over a [`Driver`].
//!
//! A driver starts the workers and makes each call; it gives back what each
//! step did ([`Step`]). The live driver runs the workers in VMs. The
//! [`Replay`] driver gives back the steps of a recorded run, so the rest of
//! the check (the judge, the list, the interface and its bytes) runs in CI.
//!
//! ```text
//! Plan ──► run_cases(driver) ──► build_list ──► interface_of ──► to_json
//!             │
//!             ├─ start ─────────► Started { mine, step }
//!             ├─ catalog ───────► engine::functions::info of each function
//!             ├─ call × each case (two runs with mocks: without, with;
//!             │    with a test database: with, without)
//!             ├─ clear_mocks after the cases of a function
//!             └─ refused
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;

use iii_fx_coverage::{FileTotal, Snapshot, Tool};
use iii_fx_scan::{
    Call, Doubt, Echo, HookLines, Inferred, Observer, Outside, Outsides, Parts, Risks, START, Scan,
    Schemas, Task, Unread, ValueFlows, Values,
};
use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::fx_obj;

use super::acts::Acts;
use super::databases::Databases;
use super::error::FxError;
use super::faults::record::{Record, Uses};
use super::faults::{Faults, Happened};
use super::helpers::code_of;
use super::hide::Hidden;
use super::json::{Json, Obj, py_str};
use super::judge::{
    Found, Handlers, Project, Ran as RanLines, Scanned, Thing, covers, does, explain_in_doubt,
    judge, judge_in_doubt, kind_of, project_of, seen_of, with_no_count,
};
use super::laws::{Laws, Tried, try_laws};
use super::list::{Checked, Fault, build_list, called, interface_of, says_something, some_of};
use super::places::{Given, resolve_addresses, resolve_paths};
use super::refusals::{self, Reasons, Refusals};
use super::repeat::Repeat;
use super::run_mocks::{Loose, no_own_mock};
use super::runs::{Runs, add_fault, add_text, did_not_run, unique};
use super::sealed_calls::{self, EngineCall, Own};
use super::shared::{self, Shown, in_process, uses_of};
use super::source::not_scanned;
use super::stack::CallsReader;
use super::take::{NO_VALUE, Take};

/// An outside connection of a step, without the traffic to the engine.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Flow {
    pub protocol: String,
    pub host: String,
    pub port: u16,
    /// `allowed`, `refused`, or `forwarded` (to a mock).
    pub action: String,
    #[serde(default)]
    pub count: u64,
}

/// A write or a delete on the disk of the VM.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FileChange {
    /// `write` or `delete`.
    pub access: String,
    pub path: String,
    /// `created`, `changed` or `deleted`.
    #[serde(default)]
    pub detail: String,
}

/// What a mock listener got: an HTTP request, a TCP connection, or a TLS start.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// `http` or `tcp`.
    #[serde(rename = "type")]
    pub kind: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub status: Option<u16>,
    /// The place of the mock in its case that answered, or None.
    #[serde(default)]
    pub mock: Option<usize>,
    #[serde(default)]
    pub tls: bool,
    /// The bytes that a tcp mock sent.
    #[serde(default)]
    pub sent: Option<u64>,
}

/// A call to the target that went through an observer of the target.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Delivered {
    pub function_id: String,
    #[serde(default)]
    pub caller_function: Option<String>,
}

/// What a test database saw in a step. A step has one for each `postgres` fixture of the
/// file, also with no statement. For a `service` it has one only when bytes went through
/// that are of no function for sure: `unexplained` says which.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DbSeen {
    /// `postgres` or `service`.
    pub engine: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    /// What was read or changed.
    pub tables: Vec<DbTable>,
    /// The statements of the worker in this step.
    pub statements: u64,
    /// `tables` explains each statement that the server ran in this step. False: a table
    /// can be missing, and what is not there is not a fact.
    pub complete: bool,
    /// The statements that `tables` does not explain, for the author: `DROP INDEX`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unexplained: Vec<String>,
}

/// A table that a step read or changed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DbTable {
    /// `read`, `write` (insert, update, create, alter) or `delete` (delete, truncate, drop).
    /// Also of a statement that matched no row, or that was rolled back.
    pub access: String,
    /// `orders`, or `schema.table` outside `public`: the names of the catalog, with
    /// no quotes. A sequence that a column owns is the table of the column.
    pub table: String,
    pub rows: u64,
    /// The statement that writes or deletes ran, and found no row.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_row: bool,
}

/// What the worker under test did in one step: its start, or one run of a case.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Step {
    /// The call (or the command of the case) ended with no error.
    pub ok: bool,
    /// How it failed: the code of the error, not its text, which can have a secret.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub found: Vec<Flow>,
    /// The names that were resolved and never connected to.
    pub dns_only: Vec<String>,
    pub files: Vec<FileChange>,
    pub requests: Vec<Request>,
    /// The function ids that the target called, or that an observer of its own called for it.
    pub calls: Vec<String>,
    /// Of `calls`, the ones that the target did not have at that time.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_own: Vec<String>,
    /// Calls through an observer that do not count for the target: see
    /// [`super::stack::CallParts::delivered`].
    pub delivered: Vec<Delivered>,
    /// Of `calls`, the ones with a known caller function.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub called_by: Vec<Delivered>,
    /// The functions of the target that a call of anybody reached.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reached: Vec<String>,
    /// The engine refused the call of the case, of a private function: no worker got it. Not a
    /// `FORBIDDEN` that the worker answers ([`super::stack::Unrouted`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
    /// The function ids whose call a function mock answered.
    pub mocked: Vec<String>,
    /// The places of the mocks of the case that answered.
    pub used: Vec<usize>,
    /// The places of the mocks of the run that answered.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub used_of_run: Vec<usize>,
    /// The functions of a call that a mock of the run answered and that no function made, for what
    /// the record says. Not in `calls`: see [`super::run_mocks`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub loose: Vec<String>,
    /// The coverage since the last step, without the effect types and the bindings.
    pub snapshot: Option<Snapshot>,
    /// Of the lines of `snapshot`, the ones that ran after the last call of `second` ended. None: no such
    /// call, or nobody knows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_second: Option<RanLines>,
    /// The calls of the target to a function that no worker registered: for the
    /// warning of the seal, not for the list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub engine: Vec<EngineCall>,
    /// What each test database of the file saw.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<DbSeen>,
    /// What the faults of the case did.
    #[serde(skip_serializing_if = "Happened::is_empty")]
    pub happened: Happened,
    /// The calls that the check made while a call of the worker waited, each with what the worker did
    /// until its end. Nothing of it is in the other keys.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub second: Vec<Second>,
    /// The function of this earlier case could still run in the step: what the check saw can be of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub beside: Option<SlowCase>,
}

/// A case with a call that has no answer until now.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SlowCase {
    pub function: String,
    pub case: String,
}

/// A `call` of `during`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Second {
    pub function: String,
    pub step: Step,
    /// It did not end while the call waited, or in the case. The step has all that the worker
    /// did after its start: nobody knows if this call or the one of the case did it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub did_not_end: bool,
}

/// The start of the target.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Started {
    /// The functions that the target registered.
    pub mine: BTreeSet<String>,
    #[serde(flatten)]
    pub step: Step,
}

/// A case of `cases.json`: `{"function", "name", "payload", "metadata", "baggage", "caller", "take",
/// "repeat", "mocks", "down"}`, or a command in the VM (`vm_command`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Case {
    pub function: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Obj>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub baggage: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<CallFrom>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub take: Vec<Take>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repeat: Vec<Repeat>,
    #[serde(default)]
    pub mocks: Vec<Obj>,
    /// The services that do not answer in this case: `redis:6379`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub down: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_command: Option<Vec<String>>,
    /// Its keys `fails`, `during` and `before`.
    #[serde(default, skip_serializing_if = "Faults::is_empty")]
    pub faults: Faults,
    /// It is the case of the file without what it breaks (see [`Case::clean`]).
    #[serde(skip)]
    pub cleaned: bool,
    /// The error that the call must end with, from `expect`. None: it must give a value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<Expected>,
    /// How long the call has. None: [`CALL_MS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Such a case that has no meaning so: only the run with what it breaks has it as it is.
    #[serde(skip)]
    pub left_out: bool,
}

/// The time of the call of a case with no `timeout_ms`: the one that a caller of the engine has
/// when it says no other one.
pub const CALL_MS: u64 = 30_000;

/// `{"error": true}` or `{"error": "OUT_OF_STOCK"}`: the planned end of a case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Expected {
    /// Any error of the function. No answer at all is not one.
    Error,
    /// The error with this code.
    Code(String),
}

impl Expected {
    /// Why `error`, the end of the call, is not the planned one. None: it is.
    fn differs(&self, error: Option<&str>) -> Option<String> {
        let planned = match self {
            Self::Error => "an error".to_string(),
            Self::Code(code) => format!("the error `{code}`"),
        };
        match (self, error) {
            (_, None) => Some(format!("a value, and `expect` says {planned}")),
            (_, Some(error))
                if [NO_ANSWER, TOO_LARGE].contains(&error) || error.starts_with(NO_VALUE) =>
            {
                Some(error.to_string())
            }
            (Self::Error, Some(_)) => None,
            (Self::Code(_), Some(error)) if error == planned => None,
            (Self::Code(_), Some(error)) => Some(format!("{error}, and `expect` says {planned}")),
        }
    }
}

impl Case {
    pub fn limit(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms.unwrap_or(CALL_MS))
    }
}

/// The `caller` of a case: how its call is made. Who the caller is, the engine says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallFrom {
    /// An observer of the check (see [`super::caller`]).
    Observer,
    /// A connection of the check for this case alone.
    Own(OwnConnection),
}

/// The `connection` of a `caller`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnConnection {
    /// None: it never says a name to the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The function that the call says it comes from, as the SDK of a worker does. None: no function.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_function: Option<String>,
    /// It makes the call this number of times, one directly after the other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<usize>,
    /// It says its name this time after the call, and not before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names_after_ms: Option<u64>,
    /// It closes this time after the call, when there is no answer yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closes_after_ms: Option<u64>,
}

/// [`Step::error`] of a case that ran out of time.
pub const NO_ANSWER: &str = "no answer in its time";
/// [`Step::error`] of a case whose call or answer the engine or an SDK did not send.
pub const TOO_LARGE: &str =
    "the error `payload_too_large`: its call or its answer is larger than a message can be";

/// One run of a case.
#[derive(Clone, Copy, Debug)]
pub struct Run<'a> {
    pub function: &'a str,
    pub case: &'a Case,
    /// The second run of a case with mocks.
    pub with_mocks: bool,
    /// The case calls a function of another worker that the target observes:
    /// the observer runs after the call, and nobody waits for it.
    pub observed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The replay has no step for this run, or the next step is of another run.
    #[error("the replay: {0}")]
    Replay(String),
    #[error("{0}")]
    Driver(String),
    /// An error of the check, with its code: the live driver's.
    #[error(transparent)]
    Fx(#[from] FxError),
}

/// What runs the workers for the check. The run loop ([`run_cases`]) is the
/// same for each driver; a driver owns the VMs and their cleanup.
pub trait Driver {
    /// Starts each worker in order, and waits until the target has registered
    /// the functions of its cases. Returns what the target did at its start.
    fn start(&mut self) -> impl Future<Output = Result<Started, RunError>> + Send;

    /// What the engine has for each function (`engine::functions::info`), by id.
    fn catalog(
        &mut self,
        functions: &BTreeSet<String>,
    ) -> impl Future<Output = Result<IndexMap<String, Json>, RunError>> + Send;

    /// Runs a case once, with its mocks or without them.
    fn call(&mut self, run: Run<'_>) -> impl Future<Output = Result<Step, RunError>> + Send;

    /// After the cases of a function: no mock stays.
    fn clear_mocks(&mut self) -> impl Future<Output = Result<(), RunError>> + Send;

    /// What the test databases saw after the last case.
    fn databases_left(&mut self) -> impl Future<Output = Result<Vec<DbSeen>, RunError>> + Send {
        async { Ok(Vec::new()) }
    }

    /// The lines of the target that ran since the last case, when the servers answer no more.
    /// `None`: nobody knows.
    fn lines_left(&mut self) -> impl Future<Output = Option<RanLines>> + Send {
        async { None }
    }

    /// True when the engine refused a second client of the target.
    fn refused(&mut self) -> impl Future<Output = Result<bool, RunError>> + Send;

    /// The calls of the target that no step took: after the start when no case runs, and
    /// after the last case. Read after [`Driver::refused`].
    fn after_last(&mut self) -> Step {
        Step::default()
    }

    /// Of `functions`, the ones that the engine hosts (`configuration::get`,
    /// `engine::*`): it has them, and no worker of the run registered them.
    /// The engine records no call to them, and they have no `interface.json`.
    fn hosted(
        &mut self,
        functions: &BTreeSet<String>,
    ) -> impl Future<Output = Result<BTreeSet<String>, RunError>> + Send;

    /// Each function that a worker of the run registered, with the worker:
    /// of two `interface.json` with one function, the one of its worker counts.
    fn registered(
        &mut self,
    ) -> impl Future<Output = Result<IndexMap<String, String>, RunError>> + Send;

    /// The values that the cases took so far, and their large texts.
    fn hidden(&self) -> Hidden {
        Hidden::default()
    }

    /// Whether the driver has [`Driver::again`]. A replay does not.
    fn calls_again(&self) -> bool {
        false
    }

    /// Calls the function of a case again, after all the steps: its answer, or how it ended. What
    /// it does is of no step.
    fn again(
        &mut self,
        _case: &Case,
    ) -> impl Future<Output = Result<Result<Value, String>, RunError>> + Send {
        async { Ok(Err("no answer".into())) }
    }

    /// What the engine refused to the workers of the run, and the connections that no worker
    /// of it explains. Read after [`Driver::refused`].
    fn refusals(&mut self) -> Refusals {
        Refusals::default()
    }
}

/// A recorded step of one run of a case.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Recorded {
    pub function: String,
    pub case: String,
    pub with_mocks: bool,
    #[serde(flatten)]
    pub step: Step,
}

/// A recorded run: the `observed.json` of a replay fixture, as the dump of the demo writes it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Observed {
    pub worker: String,
    pub tool: Option<Tool>,
    pub has_source: bool,
    /// The files that the scan reads, each with its hash.
    pub source: Option<Obj>,
    /// The `build` of the manifest of the target.
    pub build: Option<Obj>,
    /// What the compose file gives to the target.
    pub compose: Given,
    /// What its `cases.json` gives to it.
    pub test: Given,
    pub cases: Vec<Case>,
    pub start: Started,
    pub catalog: IndexMap<String, Json>,
    pub runs: Vec<Recorded>,
    /// See [`Driver::databases_left`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub databases_left: Vec<DbSeen>,
    /// See [`Driver::lines_left`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_left: Option<RanLines>,
    pub refused: bool,
    /// The engine calls of the target that no step took (see [`Driver::after_last`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub engine_left: Vec<EngineCall>,
    /// The other ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_last: Option<Step>,
    /// The functions that the engine of the run hosts (see [`Driver::hosted`]).
    pub hosted: BTreeSet<String>,
    /// Each function that a worker of the run registered, with the worker.
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub registered: IndexMap<String, String>,
    /// See [`Driver::refusals`].
    #[serde(skip_serializing_if = "Refusals::is_empty")]
    pub refusals: Refusals,
}

/// The driver of a recorded run: it gives back the recorded steps, in order.
pub struct Replay {
    observed: Observed,
    next: usize,
    /// See [`Driver::hidden`].
    pub hidden: Hidden,
}

impl Replay {
    pub fn new(observed: Observed) -> Self {
        Replay {
            observed,
            next: 0,
            hidden: Hidden::default(),
        }
    }

    /// The runs that no call asked for.
    pub fn left(&self) -> usize {
        self.observed.runs.len() - self.next
    }
}

impl Driver for Replay {
    fn hidden(&self) -> Hidden {
        self.hidden.clone()
    }

    async fn start(&mut self) -> Result<Started, RunError> {
        Ok(self.observed.start.clone())
    }

    async fn catalog(
        &mut self,
        functions: &BTreeSet<String>,
    ) -> Result<IndexMap<String, Json>, RunError> {
        let catalog = self.observed.catalog.iter();
        Ok(catalog
            .filter(|(id, _)| functions.contains(*id))
            .map(|(id, detail)| (id.clone(), detail.clone()))
            .collect())
    }

    async fn call(&mut self, run: Run<'_>) -> Result<Step, RunError> {
        let recorded = self.observed.runs.get(self.next).ok_or_else(|| {
            RunError::Replay(format!(
                "no step for `{}` of {}",
                run.case.name, run.function
            ))
        })?;
        if (
            recorded.function.as_str(),
            recorded.case.as_str(),
            recorded.with_mocks,
        ) != (run.function, run.case.name.as_str(), run.with_mocks)
        {
            return Err(RunError::Replay(format!(
                "the step {} is `{}` of {} (with mocks: {}), and the run is `{}` of {} (with mocks: {})",
                self.next,
                recorded.case,
                recorded.function,
                recorded.with_mocks,
                run.case.name,
                run.function,
                run.with_mocks
            )));
        }
        self.next += 1;
        Ok(recorded.step.clone())
    }

    async fn clear_mocks(&mut self) -> Result<(), RunError> {
        Ok(())
    }

    async fn databases_left(&mut self) -> Result<Vec<DbSeen>, RunError> {
        Ok(std::mem::take(&mut self.observed.databases_left))
    }

    async fn lines_left(&mut self) -> Option<RanLines> {
        self.observed.lines_left.take()
    }

    async fn refused(&mut self) -> Result<bool, RunError> {
        Ok(self.observed.refused)
    }

    fn after_last(&mut self) -> Step {
        let mut left = self.observed.after_last.take().unwrap_or_default();
        left.engine.append(&mut self.observed.engine_left);
        left
    }

    async fn hosted(&mut self, functions: &BTreeSet<String>) -> Result<BTreeSet<String>, RunError> {
        Ok(self
            .observed
            .hosted
            .intersection(functions)
            .cloned()
            .collect())
    }

    async fn registered(&mut self) -> Result<IndexMap<String, String>, RunError> {
        Ok(self.observed.registered.clone())
    }

    fn refusals(&mut self) -> Refusals {
        self.observed.refusals.clone()
    }
}

/// The namespace of the only publication of the bare ID, which is one of `owner`.
pub(super) fn recorded_identity<'a>(
    calls: &'a CallsReader,
    function_id: &str,
    owner: &str,
) -> Result<&'a str, &'static str> {
    calls
        .publication(function_id)
        .filter(|(namespace, worker)| *worker == owner && !namespace.trim().is_empty())
        .map(|(namespace, _)| namespace)
        .ok_or("no unambiguous recorded namespace and owner")
}

pub(super) fn publication_detail(
    function_id: &str,
    namespace: &str,
    owner: &str,
    detail: Value,
) -> Result<Json, &'static str> {
    if [
        ("function_id", function_id),
        ("namespace", namespace),
        ("worker_name", owner),
    ]
    .into_iter()
    .any(|(field, expected)| detail.get(field).and_then(Value::as_str) != Some(expected))
    {
        return Err("catalog identity does not match the recorded publication");
    }
    if detail.get("private").is_some_and(|flag| !flag.is_boolean()) {
        return Err("invalid private flag");
    }
    Ok(Json::from(&detail))
}

/// A path:// worker of the run, whose source the check reads.
#[derive(Clone, Debug, Default)]
pub struct Read {
    pub name: String,
    pub scan: Scan,
    /// What the compose file gives to it.
    pub compose: Given,
    /// What its `cases.json` gives to it: the target only.
    pub test: Given,
    /// The lines of its functions that are no code (see [`no_code_lines`]).
    pub no_code: NoCode,
}

/// {file: the lines that are no code}.
pub type NoCode = BTreeMap<String, BTreeSet<u32>>;

/// The lines of the functions of the scan in `folder` that are no code, as
/// the coverage reads a line ([`iii_fx_coverage::no_code`]): blank, a
/// comment, or only closing brackets (`})`). A file that the check cannot
/// read has none.
pub fn no_code_lines(folder: &Path, functions: &Handlers) -> NoCode {
    let mut texts: BTreeMap<&str, Vec<bool>> = BTreeMap::new();
    let mut out = NoCode::new();
    for (file, first, last) in functions.values().flatten() {
        let no_code = texts.entry(file.as_str()).or_insert_with(|| {
            std::fs::read_to_string(folder.join(file))
                .map(|text| iii_fx_coverage::no_code(&iii_fx_coverage::source_lines(&text)))
                .unwrap_or_default()
        });
        for n in (*first).max(1)..=*last {
            let Some(no_code) = no_code.get(n - 1) else {
                break;
            };
            if *no_code {
                out.entry(file.clone()).or_default().insert(n as u32);
            }
        }
    }
    out
}

/// What the check knows before the run: the target, its types with their
/// places, and what each function of the project does.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub name: String,
    /// The run of `cases.json` that the plan is of; empty for the first one.
    pub run: String,
    /// What the run gives to the target: its keys in `cases.json`, without `name` and `cases`.
    pub gives: Json,
    /// The run has the cases as the file has them, with what they break: see [`Runs::written`].
    pub written: bool,
    pub tool: Option<Tool>,
    pub cases: Vec<Case>,
    /// The mocks of the run (`mocks`).
    pub mocks: Vec<Obj>,
    pub types: Vec<Found>,
    pub sites: Vec<Call>,
    pub observing: Vec<Observer>,
    /// The targets of the observers whose source the scan cannot read.
    pub unread_sources: BTreeSet<String>,
    /// The lines of the handler of each function. None: the target has no source.
    pub handlers: Option<Handlers>,
    /// The functions that can run first when somebody calls each one (see `Scan::entries`).
    pub entries: Handlers,
    /// The lines of `handlers` that a call can run, when its registration runs more (see `Scan::called`).
    pub called: Handlers,
    /// The lines of `handlers` with other code too (see `Scan::parts`).
    pub parts: Parts,
    /// The lines of `handlers` that only the hooks of the function run (see `Scan::hooks`).
    pub hooks: BTreeMap<String, HookLines>,
    /// The tasks of the target that do work for its functions.
    pub tasks: Vec<Task>,
    /// The lines of each function, closure and loop of a file (see `Scan::bodies`).
    pub bodies: BTreeMap<String, BTreeSet<(usize, usize)>>,
    pub laws: BTreeMap<String, Vec<String>>,
    /// The codes of the errors that each function states (see `Scan::throws`).
    pub throws: BTreeMap<String, Vec<String>>,
    /// The private functions of the workers of the project.
    pub private: BTreeSet<String>,
    pub project: Project,
    /// The `interface.json` of the other workers, by name: what each called
    /// function does (its `from` items).
    pub files: IndexMap<String, Obj>,
    /// The files of the target that its interface depends on, each with its hash.
    pub source: Option<Obj>,
    /// The `build` of the manifest of the target: the build that the check ran.
    pub build: Option<Obj>,
    /// Warnings of the source of the target: a local path dependency, a file
    /// of the library older than the interface of a called worker.
    pub warnings: Vec<String>,
    /// ERRORs of the build of the target, each one of each function.
    pub faults: Vec<String>,
    /// The `fn` definitions of JavaScript and TypeScript of the target whose
    /// id is the name of the function: the run must register each id.
    pub inferred: Vec<Inferred>,
    /// The schemas that the TypeScript types of the target's handlers give:
    /// a function that registered no schema in the run gets them.
    pub schemas: BTreeMap<String, Schemas>,
    /// The configuration entry of the target (`III_CONFIG_NAME`): the one entry that
    /// the seal opens to it.
    pub config_name: String,
    /// The registrations of the target whose code the scan cannot read.
    pub unread: Vec<Unread>,
    /// The files of the target that the scan does not read (see [`iii_fx_scan::MOST_STEPS`]).
    pub left_out: Vec<String>,
    /// The files of the target that the generator wrote, read before the run: the scan and
    /// `source` do not have them.
    pub generated: BTreeSet<String>,
    /// The lines of the functions of the target that are no code.
    pub no_code: NoCode,
    /// What the code of the target can do that a fault can hide (see `Scan::risks`).
    pub risks: Risks,
    /// The calls of other code in the files of the target (see `Scan::outside`).
    pub outside: Outsides,
    /// The lines of the target that give a value to the code after them (see `Scan::values`).
    pub values: Values,
    /// Where the values of the calls go (see `Scan::flows`).
    pub flows: ValueFlows,
    /// The code of the target that runs with no call (see `Scan::implicit`).
    pub implicit: Risks,
    /// The code around the functions of Rust that only give back what they get (see `Scan::echoes`).
    pub echoes: BTreeMap<String, Echo>,
    /// Why no function of the target is `confirmed` (see `Doubt::limits`).
    pub limits: Vec<String>,
    /// Why a function is not `confirmed`, by its id (see `Scan::limits`).
    pub limits_of: BTreeMap<String, Vec<String>>,
}

/// The code of which `interface.json` can say too much or nothing: a hook that each function
/// has, and an effect that no function has.
fn not_shown(scan: &Scan) -> Vec<String> {
    let doubts = scan.doubts.iter().map(|doubt| {
        let Doubt {
            file, line, why, ..
        } = doubt;
        format!("{file}:{line}: {why}.")
    });
    let limits = scan.limits.iter().map(|limit| {
        let functions: Vec<String> = limit.functions.iter().map(|id| format!("`{id}`")).collect();
        format!(
            "{}:{}: {}: at most `declared`: {}.",
            limit.file,
            limit.line,
            limit.why,
            some_of(&functions)
        )
    });
    let doubts = doubts.chain(limits);
    let calls = scan.calls.iter().filter(|call| call.functions.is_empty());
    let calls = calls.map(|call| {
        let what = match &call.target {
            Some(id) => format!("the call of `{id}`"),
            None => format!("the call of `{}`, an id not known", call.text),
        };
        (&call.file, call.line, what)
    });
    let types = scan.types.iter().filter(|t| t.functions.is_empty());
    let types = types.map(|t| (&t.file, t.line, format!("the type `{}`", t.text)));
    let hidden = calls.chain(types).map(|(file, line, what)| {
        format!(
            "{file}:{line}: {what} is in no function and not in the start of the worker, so \
             `interface.json` does not have it. Code that the scan does not read can run it, as a \
             library that calls a callback."
        )
    });
    let mut out: Vec<String> = doubts.chain(hidden).collect();
    out.dedup();
    out
}

impl Plan {
    /// `read` has each path:// worker of the run, in the order of the start; the
    /// target is the one named `name`, when it has source. `interfaces` are the
    /// `interface.json` of the dependencies of the target; they are its `files` too.
    pub fn new(
        name: &str,
        tool: Option<Tool>,
        cases: Vec<Case>,
        read: &[Read],
        interfaces: &IndexMap<String, Obj>,
    ) -> Self {
        let resolved: Vec<Vec<Found>> = read
            .iter()
            .map(|worker| {
                let mut types: Vec<Found> = worker.scan.types.iter().map(Found::from).collect();
                // A type can name a key in place of a host, a folder or a file.
                resolve_addresses(&mut types, &worker.compose, &worker.test);
                resolve_paths(&mut types, &worker.compose, &worker.test);
                types
            })
            .collect();
        let scanned: Vec<Scanned> = read
            .iter()
            .zip(&resolved)
            .map(|(worker, types)| Scanned {
                name: &worker.name,
                types,
                sites: &worker.scan.calls,
                functions: &worker.scan.functions,
                unread: &worker.scan.unread,
            })
            .collect();
        let mut plan = Plan {
            name: name.to_string(),
            config_name: name.to_string(),
            tool,
            cases,
            private: read
                .iter()
                .flat_map(|worker| worker.scan.private.iter().cloned())
                .collect(),
            project: project_of(&scanned, interfaces),
            files: interfaces.clone(),
            ..Plan::default()
        };
        if let Some(at) = read.iter().position(|worker| worker.name == name) {
            // As the VM gets it: the env of `cases.json` after the one of compose.
            let env_name = |given: &Given| {
                given
                    .env
                    .as_obj()
                    .and_then(|env| env.get("III_CONFIG_NAME"))
                    .map(py_str)
            };
            if let Some(config_name) =
                env_name(&read[at].test).or_else(|| env_name(&read[at].compose))
            {
                plan.config_name = config_name;
            }
            let Given { env, config } = read[at].test.clone();
            plan.gives = fx_obj! { "env" => env, "config" => config }.into();
            let scan = &read[at].scan;
            plan.types = resolved[at].clone();
            plan.sites = scan.calls.clone();
            plan.observing = scan.observers.clone();
            plan.unread_sources = scan.unread_sources.clone();
            plan.handlers = Some(scan.functions.clone());
            plan.entries = scan.entries.clone();
            plan.called = scan.called.clone();
            plan.parts = scan.parts.clone();
            plan.hooks = scan.hooks.clone();
            plan.tasks = scan.tasks.clone();
            plan.bodies = scan.bodies.clone();
            plan.risks = scan.risks.clone();
            plan.values = scan.values.clone();
            plan.flows = scan.flows.clone();
            plan.implicit = scan.implicit.clone();
            plan.echoes = scan.echoes.clone();
            let limits = scan.doubts.iter().filter(|doubt| doubt.limits);
            let limits = limits.map(
                |Doubt {
                     file, line, why, ..
                 }| format!("{file}:{line}: {why}"),
            );
            plan.limits = limits.collect();
            for limit in &scan.limits {
                let why = format!("{}:{}: {}", limit.file, limit.line, limit.why);
                for id in &limit.functions {
                    let of = plan.limits_of.entry(id.clone()).or_default();
                    of.push(why.clone());
                }
            }
            plan.laws = scan.laws.clone();
            plan.outside = scan.outside.clone();
            plan.throws = scan.throws.clone();
            plan.inferred = scan.inferred.clone();
            plan.schemas = scan.schemas.clone();
            plan.unread = scan.unread.clone();
            plan.left_out = scan.left_out.clone();
            plan.no_code = read[at].no_code.clone();
            plan.warnings = not_shown(scan);
        }
        plan
    }

    /// The target has source: a path:// worker.
    pub fn has_source(&self) -> bool {
        self.handlers.is_some()
    }

    /// The name of a case for the author. The cases of two runs can have one name.
    fn shown_case(&self, case: &str) -> String {
        match self.run.as_str() {
            "" => format!("`{case}`"),
            run => format!("`{case}` of the run `{run}`"),
        }
    }
}

/// What the target did at its start.
#[derive(Clone, Debug, Default)]
pub struct Start {
    pub seen: IndexMap<Thing, Vec<usize>>,
    /// What no type explained in the start step or in a refused step, each step by
    /// itself: the type that explains it in another step is no proof.
    pub unexplained: Vec<Thing>,
    /// The types of `start` whose line ran.
    pub ran: BTreeSet<usize>,
    /// The lines that ran at the start, or None without coverage.
    pub lines: Option<RanLines>,
    /// The coverage of the files at the start.
    pub files: BTreeMap<String, FileTotal>,
    /// The engine refused a second client of the target.
    pub refused: bool,
    /// What the test databases saw.
    pub databases: Databases,
}

/// What the mocks of the cases of a function did.
#[derive(Clone, Debug, Default)]
pub struct MockSums {
    pub given: usize,
    pub used: usize,
    /// The lines that ran only with the mocks.
    pub new_lines: BTreeMap<String, BTreeSet<u32>>,
}

/// What the cases of one function did.
#[derive(Clone, Debug, Default)]
pub struct Function {
    /// The cases that ran as the file has them.
    pub cases: usize,
    /// The other ones: see [`Case::left_out`].
    pub left_out: usize,
    /// A run ended at a refused connection, or at a request with no mock.
    pub stopped: bool,
    /// The lines that the cases ran: `{file: "12-14,20"}`.
    pub lines: IndexMap<String, String>,
    pub seen: IndexMap<Thing, Vec<usize>>,
    /// The types whose line ran.
    pub ran: BTreeSet<usize>,
    pub warnings: Vec<String>,
    pub mocks: Option<MockSums>,
    /// What the test databases saw.
    pub databases: Databases,
    /// The calls in `seen` that are there only as the calls of its handler in the
    /// steps of others: they are no proof that the check read its code.
    pub copied: std::collections::HashSet<Thing>,
    /// What no type explained in one of the runs: the type that explains it in another run is no
    /// proof. Empty with one run.
    pub unexplained: Vec<Thing>,
}

/// What the cases of one run say of a private function.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrivateRun {
    /// Why no case proves it, or None (see [`Private::no_proof`]).
    pub no_proof: Option<&'static str>,
    /// It ran in a step that shows no one function.
    pub doubt: bool,
    /// It has cases, and the engine refused each of these.
    pub refused: bool,
    /// Its lines, when it states no effect.
    pub told: Told,
}

impl PrivateRun {
    /// Why no case of the runs proves the function. `None`: one does. The reason is the one that a
    /// run with all of their cases gives, but for a function whose parts ran in two runs.
    ///
    /// A line can do nothing in a run with no address in its configuration, and connect in another
    /// one. So a case with no effect shows a line only for the runs that give the worker the same.
    pub fn no_proof_of(runs: &[(&Json, &PrivateRun)]) -> Option<&'static str> {
        let why = || runs.iter().filter_map(|(_, run)| run.no_proof);
        // It ran, and nobody can tell whose run it was: no other run changes that.
        let stays = why().find(|why| [NOT_CALLED, NOT_CLEAR].contains(why));
        let ran = |(_, run): &(_, &PrivateRun)| run.no_proof.is_none_or(|why| why == NOT_TOLD);
        if stays.is_some() || !runs.iter().any(ran) {
            return stays.or_else(|| why().next());
        }
        let lines = runs.iter().map(|(gives, run)| (*gives, &run.told));
        Told::not_shown(&lines.collect::<Vec<_>>()).map(|_| NOT_TOLD)
    }
}

/// The lines of a function that states no effect, in the cases of one run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Told {
    /// The ones that a case must show. The engine refuses the cases of a private function: each line
    /// that ran in the cases of others. For another function: the ones that ran in the case of
    /// another one, in a step with an effect.
    pub lines: Lines,
    /// The ones in a step that shows what they do: of a case that passes, with no effect at all, or
    /// of the function itself, where each effect needs a type.
    pub shown: Lines,
    /// The ones in a case of the function itself that failed: it can stop before the effect.
    pub failed: Lines,
    /// The ones in any case that passed.
    pub passed: Lines,
}

impl Told {
    /// The first line that no run shows, of the runs that give the worker the same: the place of
    /// its run, its file and its number. A line that ran only in cases that failed, as the one that
    /// makes an error, has no case that passes: one that failed shows it.
    pub fn not_shown<'a>(runs: &[(&Json, &'a Told)]) -> Option<(usize, &'a str, u32)> {
        let is_shown = |gives: &Json, file: &str, line: u32| {
            let is_in = |of: &Lines| of.get(file).is_some_and(|of| of.contains(&line));
            let mut same = runs.iter().filter(|(other, _)| *other == gives);
            let is_error = !runs.iter().any(|(_, told)| is_in(&told.passed));
            same.any(|(_, told)| is_in(&told.shown) || is_error && is_in(&told.failed))
        };
        let lines = runs.iter().enumerate().flat_map(|(at, (gives, told))| {
            let of_file = |(file, lines): (&'a String, &'a BTreeSet<u32>)| {
                lines.iter().map(move |line| (file.as_str(), *line))
            };
            let lines = told.lines.iter().flat_map(of_file);
            lines.map(move |(file, line)| (at, *gives, file, line))
        });
        let mut left = lines.filter(|(_, gives, file, line)| !is_shown(gives, file, *line));
        left.next().map(|(at, _, file, line)| (at, file, line))
    }
}

/// The coverage of the target since its start.
#[derive(Clone, Debug)]
pub struct Coverage {
    pub tool: Tool,
    pub files: BTreeMap<String, FileTotal>,
}

/// {file: lines}.
pub type Lines = BTreeMap<String, BTreeSet<u32>>;
/// {function: {file: lines}}.
pub type ShownLines = BTreeMap<String, Lines>;

/// What the run gives to the list.
#[derive(Clone, Debug, Default)]
pub struct RunResult {
    pub start: Start,
    /// A warning for each call of such a step.
    pub refused_warnings: Vec<String>,
    /// The functions with such a step: their cases ran no function.
    pub not_run: BTreeSet<String>,
    /// The functions of the target with cases, when the engine refused each of these and no case
    /// of another function proves them (see [`Private`]), each with the reason.
    pub no_case_ran: BTreeMap<String, &'static str>,
    /// The lines of the private functions that the cases of other functions ran and explain.
    pub shown: ShownLines,
    /// Each private function of the target.
    pub private: BTreeMap<String, PrivateRun>,
    /// Each other one that states no effect.
    pub told: BTreeMap<String, Told>,
    /// For each private function that ran in the case of a function that calls it, the other
    /// functions of the target that ran in these cases.
    pub ran_with: BTreeMap<String, BTreeSet<String>>,
    /// The functions with a case that failed, each with its first one.
    pub failed: BTreeMap<String, String>,
    /// The functions with a case that failed, and nothing in the case says that it can.
    pub not_planned: BTreeSet<String>,
    /// The same as `failed`, of the cases without what they break in the file.
    pub failed_clean: BTreeMap<String, String>,
    /// The functions with a case that passed.
    pub passed: BTreeSet<String>,
    /// The places in [`Plan::cases`] of the cases that gave a value.
    pub good: BTreeSet<usize>,
    /// The codes of the errors that the cases of each function planned and got.
    pub errors: BTreeMap<String, BTreeSet<String>>,
    /// The lines that ran only in a run without the mocks of a case that failed, each with the
    /// case.
    pub unproved: BTreeMap<String, BTreeMap<u32, String>>,
    /// The other lines that ran, at the start or in a case.
    pub proved: BTreeMap<String, BTreeSet<u32>>,
    /// Each line that ran after the start. `None`: the check does not know all of them.
    pub after_start: Option<BTreeMap<String, BTreeSet<u32>>>,
    /// What the cases with a fault say.
    pub faults: Record,
    /// What the mocks of the run answered.
    pub loose: Loose,
    /// The start and each step, for the lines that functions share. Empty in a run with what its
    /// cases break: its steps are in `faults`.
    pub steps: Vec<Shown>,
    /// Each case with no answer, with no value for its `take` or with a message that is too large,
    /// with its function.
    pub no_answer: Vec<(String, String)>,
    /// The functions with a step that has a [`Step::beside`], and the first one of each.
    pub beside: BTreeMap<String, SlowCase>,
    pub functions: IndexMap<String, Function>,
    pub coverage: Option<Coverage>,
    /// The private functions that ran in a case with a table that they have no type for, each
    /// with what the database saw.
    pub untyped_tables: BTreeMap<String, BTreeSet<String>>,
    pub mine: BTreeSet<String>,
    pub catalog: IndexMap<String, Json>,
    /// The engine calls of each step (see [`Step::engine`]), then the ones that no step
    /// took ([`Driver::after_last`]), each once, in order.
    pub engine: Vec<EngineCall>,
    /// The calls to a function that nobody had. Nothing ran, but in a project with that
    /// function it runs: the function has a `call` item for it.
    pub absent: Vec<Absent>,
    /// The functions of the target that a call reached: of a case, or of a worker.
    pub reached: BTreeSet<String>,
    /// For a function of the cases, the functions of the target whose lines ran in them.
    pub touched: BTreeMap<String, BTreeSet<String>>,
    /// For [`START`] and each function of the cases, the places in [`Plan::observing`] whose
    /// line ran.
    pub made: BTreeMap<String, BTreeSet<usize>>,
}

/// A call to a function that nobody had, and a function that it counts for.
#[derive(Clone, Debug, PartialEq)]
pub struct Absent {
    /// A function of the worker, or [`START`].
    pub function: String,
    pub call: EngineCall,
    /// The function and the case whose own call the engine refused: its step counts for the
    /// start.
    pub in_refused: Option<(String, String)>,
}

/// Takes from `absent` the calls of the background: with no caller function, and the worker makes
/// the same at its start and while the cases run, or in the step of a case that the engine
/// refused, which ran no function. The step that has the call is there by chance. Gives their ids.
pub(super) fn take_background(absent: &mut Vec<Absent>) -> BTreeSet<String> {
    let ids = |which: fn(&Absent) -> bool| -> BTreeSet<String> {
        absent
            .iter()
            .filter(|absent| absent.call.caller_function.is_none() && which(absent))
            .map(|absent| absent.call.function_id.clone())
            .collect()
    };
    let at_start = ids(|absent| absent.function == START && absent.in_refused.is_none());
    let in_refused = ids(|absent| absent.in_refused.is_some());
    let in_cases = ids(|absent| absent.function != START);
    let background = &(&at_start & &in_cases) | &in_refused;
    absent.retain(|absent| {
        absent.call.caller_function.is_some() || !background.contains(&absent.call.function_id)
    });
    background
}

/// The calls of a step to a function that nobody had: of each of `keys`, and of the function
/// whose handler made it.
fn absent_of(
    step: &Step,
    keys: &[String],
    in_refused: Option<(&str, &str)>,
    mine: &impl Fn(&str) -> bool,
) -> Vec<Absent> {
    let mut out = Vec::new();
    for call in step.engine.iter().filter(|call| call.nobody) {
        let caller = call.caller_function.iter().filter(|caller| mine(caller));
        for function in keys.iter().chain(caller) {
            out.push(Absent {
                function: function.clone(),
                call: call.clone(),
                in_refused: in_refused.map(|(id, case)| (id.into(), case.into())),
            });
        }
    }
    out
}

/// The warning for what the step of a refused case had.
fn of_the_start(function_id: &str, case: &str, thing: &Thing) -> String {
    format!(
        "{function_id}, case {case}: the engine refused the call, and the step had a {}: it counts for the start of the worker, which interface.json does not list",
        thing.text()
    )
}

/// The functions of the target with a line that ran.
fn touched_by(plan: &Plan, ran: &RanLines, mine: &impl Fn(&str) -> bool) -> BTreeSet<String> {
    let has_line = |(file, first, last): &(String, usize, usize)| {
        ran.get(file).is_some_and(|lines| {
            lines
                .iter()
                .any(|&n| (*first..=*last).contains(&(n as usize)))
        })
    };
    plan.handlers
        .iter()
        .flatten()
        .filter(|(function, ranges)| mine(function) && ranges.iter().any(has_line))
        .map(|(function, _)| function.clone())
        .collect()
}

/// The functions that `ids` call, by the code, and the ones that these call.
pub(super) fn does_call(ids: &[String], project: &Project) -> BTreeSet<String> {
    let does = ids.iter().flat_map(|id| does(id, project));
    let calls = does.filter(|effect| kind_of(effect) == Some("call"));
    calls
        .filter_map(|call| call.get("function").map(py_str))
        .collect()
}

/// Only a hook of the function runs these lines.
fn is_of_hook(plan: &Plan, id: &str, lines: &(String, usize, usize)) -> bool {
    let hooks = plan.hooks.get(id);
    hooks.is_some_and(|hooks| hooks.all().any(|span| span == lines))
}

/// True when the engine has the function as private.
pub(super) fn is_private(catalog: &IndexMap<String, Json>, function_id: &str) -> bool {
    let detail = catalog.get(function_id).and_then(Json::as_obj);
    detail.and_then(|detail| detail.get("private")) == Some(&Json::Bool(true))
}

/// The functions that do nothing: they only give back what they get, and nothing in the code around
/// them can have an effect.
fn idle_of(plan: &Plan) -> BTreeSet<&str> {
    let acts = Acts::of(&plan.risks, &plan.implicit, &plan.flows);
    // The code of a registration gives a text or a JSON value, so a call of the function has none of it.
    let at_start = Acts::of(&plan.risks, &Risks::new(), &plan.flows);
    let is_idle = |(id, around): &(&String, &Echo)| {
        let own = code_of(plan, id);
        !own.is_empty()
            && own.iter().all(|(file, ..)| at_start.knows(file))
            && !around.registered.iter().any(|code| at_start.is_in(code))
            && !around.called.iter().any(|code| acts.is_in(code))
    };
    let idle = plan.echoes.iter().filter(is_idle);
    idle.map(|(id, _)| id.as_str()).collect()
}

/// The private functions of the target. The engine refuses each case of them: a case of a function
/// that calls one, in which the worker ran it, is its proof. No observer can call one: the engine
/// refuses a private target.
struct Private<'a> {
    /// The parts of each one: its handler, and the local functions that it names.
    parts: BTreeMap<&'a str, Vec<Part<'a>>>,
    /// The ones with a run that can be of another, or with a thing that nobody explains, and which
    /// of the two: no other run is a proof of them.
    doubt: BTreeMap<&'a str, &'static str>,
    /// The coverage of the start.
    start: Option<&'a Snapshot>,
    /// The lines of each one in the steps of the cases that the engine did not refuse.
    lines: ShownLines,
    /// The ones of `lines` in the step of a function that calls it.
    shown: ShownLines,
    /// The ones of `shown` in the step of a case that passes and saw calls only.
    no_effect: ShownLines,
    /// The ones that have no type and no call in the code.
    bare: BTreeSet<&'a str>,
    /// The ones of `bare` that do nothing (see [`idle_of`]): an effect that a type of another function
    /// states is of that one.
    idle: BTreeSet<&'a str>,
    /// The other private ones with the same code.
    same: BTreeMap<&'a str, Vec<&'a str>>,
    /// The ones with a run of a line that no other function has, in the case of a function that
    /// calls them. The engine has no record of such a call: the SDK makes it in the process.
    called: BTreeSet<&'a str>,
    /// The ones with a line in a step with a thing that has no type or no caller.
    not_clear: BTreeSet<&'a str>,
}

struct Part<'a> {
    lines: &'a (String, usize, usize),
    /// Only a hook runs it, for an observer: it shows no run of the function.
    of_hook: bool,
    /// A call of another function runs no line of it, but for a private one with the same code: one
    /// closure that the worker registers for some ids.
    own: bool,
    ran: bool,
    /// It ran in a step of `Private::shown`, also when another function has its lines too.
    seen: bool,
}

impl Part<'_> {
    /// Its lines that are in the step.
    fn lines_in(&self, snapshot: &Snapshot) -> impl Iterator<Item = usize> {
        let (file, first, last) = self.lines;
        let lines = snapshot.last.get(file).into_iter().flatten();
        let lines = lines.map(|&n| n as usize);
        lines.filter(|n| (*first..=*last).contains(n))
    }

    /// The code of it ran in the step. The statement that registers a handler can be on its first
    /// and its last line: one of these counts only when it ran in full now, and not at the start.
    fn ran_in(&self, snapshot: &Snapshot, start: Option<&Snapshot>) -> bool {
        let (file, first, last) = self.lines;
        self.lines_in(snapshot).any(|n| {
            let edge = n == *first || n == *last;
            let was_open = || start.is_some_and(|start| is_open(start, file, n));
            (!edge || was_open()) && !is_open(snapshot, file, n)
        })
    }
}

/// The line did not run in full since the start.
fn is_open(snapshot: &Snapshot, file: &str, n: usize) -> bool {
    snapshot.total.get(file).is_some_and(|total| {
        let mut lines = total.partly.iter().chain(&total.not_run);
        lines.any(|(at, _)| *at as usize == n)
    })
}

impl<'a> Private<'a> {
    fn new(plan: &'a Plan, catalog: &IndexMap<String, Json>, start: &'a Step) -> Self {
        let ids = || plan.handlers.iter().flat_map(BTreeMap::keys);
        let codes: BTreeMap<&str, &[_]> =
            ids().map(|id| (id.as_str(), code_of(plan, id))).collect();
        let private = || {
            ids()
                .filter(|id| is_private(catalog, id))
                .map(String::as_str)
        };
        let same_as = |id: &str| -> Vec<&'a str> {
            let is_same = |other: &&str| *other != id && codes[other] == codes[id];
            private().filter(is_same).collect()
        };
        let same: BTreeMap<&str, Vec<&str>> = private().map(|id| (id, same_as(id))).collect();
        let own = |id: &str, (file, first, last): &(String, usize, usize)| {
            let others = codes.iter().filter(|(other, _)| **other != id);
            let mut others = others.filter(|(other, _)| !same[id].contains(other));
            !others.any(|(_, parts)| {
                let mut parts = parts.iter();
                parts.any(|(of, from, to)| of == file && from <= last && first <= to)
            })
        };
        let parts_of = |id: &'a str| {
            let part = |lines| Part {
                lines,
                of_hook: is_of_hook(plan, id, lines),
                own: own(id, lines),
                ran: false,
                seen: false,
            };
            (id, codes[id].iter().map(part).collect())
        };
        let bare: BTreeSet<&str> = ids()
            .map(String::as_str)
            .filter(|id| does(id, &plan.project).is_empty())
            .collect();
        Private {
            parts: private().map(parts_of).collect(),
            same,
            start: start.snapshot.as_ref(),
            doubt: BTreeMap::new(),
            lines: BTreeMap::new(),
            shown: BTreeMap::new(),
            no_effect: BTreeMap::new(),
            idle: idle_of(plan).intersection(&bare).copied().collect(),
            bare,
            called: BTreeSet::new(),
            not_clear: BTreeSet::new(),
        }
    }

    /// Adds the step of a case. `calls`: what the function of the case calls. `clear`: each thing
    /// of the step has a type or a caller. `effects`: the step saw more than calls. `passes`: the
    /// case passes with it.
    fn add(
        &mut self,
        step: &Step,
        calls: &BTreeSet<String>,
        clear: bool,
        effects: bool,
        passes: bool,
    ) {
        let Some(snapshot) = &step.snapshot else {
            return;
        };
        for (&id, parts) in &mut self.parts {
            let is_in = |part: &Part| part.lines_in(snapshot).next().is_some();
            let mut its = parts.iter().filter(|part| part.own && !part.of_hook);
            let ran = its.any(|part| part.ran_in(snapshot, self.start));
            // Without a call, a loop of the worker ran it.
            let called = !step.refused && calls.contains(id);
            let mut same = self.same[id].iter();
            let of_same = !step.refused && same.any(|other| calls.contains(*other));
            // One that does nothing does it for each caller.
            if ran && !called && !of_same && !self.idle.contains(id) {
                self.doubt.insert(id, NOT_CALLED);
            } else if !clear && parts.iter().any(|part| part.own && is_in(part)) {
                self.doubt.entry(id).or_insert(NOT_CLEAR);
            }
            if !clear && parts.iter().any(is_in) {
                self.not_clear.insert(id);
            }
            if ran && called {
                self.called.insert(id);
            }
            for part in parts.iter_mut().filter(|_| !step.refused) {
                part.seen |= called && part.ran_in(snapshot, self.start);
                let into = [
                    Some(&mut self.lines),
                    called.then_some(&mut self.shown),
                    (called && passes && !effects).then_some(&mut self.no_effect),
                ];
                for into in into.into_iter().flatten() {
                    let lines = part.lines_in(snapshot).map(|n| n as u32);
                    let of_id = into.entry(id.to_string()).or_default();
                    of_id.entry(part.lines.0.clone()).or_default().extend(lines);
                }
            }
            // A case that fails can stop before the function does what it does.
            for part in parts.iter_mut().filter(|_| ran && called && passes) {
                part.ran |= if part.own {
                    part.ran_in(snapshot, self.start)
                } else {
                    is_in(part)
                };
            }
        }
    }

    /// For each function with no type and no call in the code, and with no doubt: its lines in the
    /// cases of the functions that call it, when its handler ran in them and each thing of these
    /// steps has a type or a caller. A part that ran in full at the start, such as the statement
    /// that registers a function by its name, shows no run: a line of its own must show it.
    fn shown(mut self) -> ShownLines {
        let at_start = |part: &Part| {
            let (file, first, last) = part.lines;
            let ran = |start| (*first..=*last).all(|n| !is_open(start, file, n));
            self.start.is_some_and(ran)
        };
        self.shown.retain(|id, _| {
            let id = id.as_str();
            let ran = |part: &Part| part.seen || at_start(part);
            self.bare.contains(id)
                && self.called.contains(id)
                && !self.doubt.contains_key(id)
                && !self.not_clear.contains(id)
                && self.parts[id].iter().filter(|part| !part.of_hook).all(ran)
        });
        self.shown
    }

    /// The lines of the function in `of`, when it states no effect.
    fn of_bare(&self, of: &ShownLines, id: &str) -> Lines {
        let lines = of.get(id).filter(|_| self.bare.contains(id));
        lines.cloned().unwrap_or_default()
    }

    /// The private functions that ran in the step of a case whose function calls them.
    fn ran_for(&self, step: &Step, calls: &BTreeSet<String>) -> Vec<&'a str> {
        let snapshot = step.snapshot.as_ref().filter(|_| !step.refused);
        let ran = |snapshot: &Snapshot, parts: &[Part]| {
            let mut own = parts.iter().filter(|part| part.own && !part.of_hook);
            own.any(|part| part.ran_in(snapshot, self.start))
        };
        let called = self.parts.iter().filter(|(id, _)| calls.contains(**id));
        called
            .filter(|(_, parts)| snapshot.is_some_and(|snapshot| ran(snapshot, parts)))
            .map(|(id, _)| *id)
            .collect()
    }

    /// The lines that ran in the step for each of these, and that no other function has. Not of one
    /// that states no effect and can have one: [`Private::shown`] has its lines.
    fn own_lines(&self, step: &Step, calls: &BTreeSet<String>) -> ShownLines {
        let ran = self.ran_for(step, calls).into_iter();
        let ran = ran.filter(|id| !self.bare.contains(id) || self.idle.contains(id));
        let lines_of = |id: &str| {
            let mut out = Lines::new();
            for part in self.parts[id].iter().filter(|part| part.own) {
                let lines = step.snapshot.iter().flat_map(|step| part.lines_in(step));
                let of_file = out.entry(part.lines.0.clone()).or_default();
                of_file.extend(lines.map(|n| n as u32));
            }
            out
        };
        ran.map(|id| (id.to_string(), lines_of(id))).collect()
    }

    /// The functions that state no effect, and can have one, whose lines of the step are in
    /// `Private::shown`.
    fn bare_of(&self, step: &Step, calls: &BTreeSet<String>) -> Vec<String> {
        let ids = self.parts.keys().filter(|_| !step.refused);
        let ids = ids.filter(|id| self.bare.contains(*id) && !self.idle.contains(*id));
        let ids = ids.filter(|id| calls.contains(**id));
        ids.map(|id| id.to_string()).collect()
    }

    /// Why no case proves the function. `None`: it has no doubt, and a line ran in each part. One
    /// of them is the handler.
    fn no_proof(&self, id: &str) -> Option<&'static str> {
        let parts = self.parts.get(id).into_iter().flatten();
        let parts: Vec<&Part> = parts.filter(|part| !part.of_hook).collect();
        if parts.is_empty() {
            return Some(NO_RUN);
        }
        // Each line of it is an edge that ran in full at the start: no case can show a run.
        let at_start = |part: &Part| {
            let (file, first, last) = part.lines;
            let ran = |n| self.start.is_some_and(|start| !is_open(start, file, n));
            part.own && *last <= first + 1 && ran(*first) && ran(*last)
        };
        match self.doubt.get(id) {
            Some(&doubt) => Some(doubt),
            None if parts.iter().all(|part| part.ran) => {
                let shows_none = self.no_effect.get(id) == self.lines.get(id);
                let can_act = self.bare.contains(id) && !self.idle.contains(id);
                (can_act && !shows_none).then_some(NOT_TOLD)
            }
            None if parts.iter().all(|part| !part.own) => Some(SHARED),
            None if parts.iter().any(|part| !part.ran && at_start(part)) => Some(AT_START),
            None => Some(NO_RUN),
        }
    }
}

const NOT_CALLED: &str = "it ran in the step of a function that does not call it in the code, such as through an observer, after the answer or in a loop, and then no other run shows whose it is.";
const NOT_CLEAR: &str = "it ran in a step with a thing that has no type or no caller.";
/// `{id}`: the function.
const NOT_TOLD: &str = "it states no effect, and it ran in a step with an effect that a type of another function states: no run shows whose it is. Add a case of a function that calls {id} and has no effect of its own.";
const SHARED: &str = "another function has the same lines.";
const AT_START: &str = "the lines of its handler in the registration, or of a local function that it names, also ran at the start, so no case shows that it ran. When the registration has the whole handler, a line between its first and its last one can show it.";
const NO_RUN: &str = "no case that passes shows that it ran: a case with mocks counts only in its run with them. Add a case of a public function that calls it.";

/// The places in `observers` whose line ran.
fn made_by(observers: &[Observer], ran: &RanLines) -> BTreeSet<usize> {
    let has_line = |observer: &Observer| {
        let line = u32::try_from(observer.line).ok();
        ran.get(&observer.file)
            .is_some_and(|lines| line.is_some_and(|line| lines.contains(&line)))
    };
    let mut out = BTreeSet::new();
    out.extend((0..observers.len()).filter(|&at| has_line(&observers[at])));
    out
}

/// The cases by function id, in the order of the file.
pub fn by_function(cases: &[Case]) -> IndexMap<&str, Vec<&Case>> {
    let mut out: IndexMap<&str, Vec<&Case>> = IndexMap::new();
    for case in cases {
        out.entry(case.function.as_str()).or_default().push(case);
    }
    out
}

/// The steps of a function that come one after the other.
struct Steps<'a> {
    function: &'a str,
    /// The cases as the file has them. Else they run again, without their mocks.
    as_written: bool,
    /// The places of the cases in the plan.
    cases: Vec<usize>,
}

/// The order of the steps: each case as the file has it, then the cases with mocks again, without
/// them. A call that nobody answers can break a client of the worker for all that comes after it,
/// and a function with a broken client can do less and still pass. So nothing of the file comes
/// after these steps. The run with what the cases break has only the first ones: the run before it
/// did the others.
fn in_order(plan: &Plan) -> Vec<Steps<'_>> {
    let mut out = Vec::new();
    for as_written in [true, false] {
        if !as_written && plan.written {
            break;
        }
        // The order of `by_function`.
        let mut of: IndexMap<&str, Vec<usize>> = IndexMap::new();
        for (at, case) in plan.cases.iter().enumerate() {
            if as_written || !case.mocks.is_empty() {
                // One that is left out has its place: a case can take a value from one before it.
                let of = of.entry(case.function.as_str()).or_default();
                of.extend((!as_written || !case.left_out).then_some(at));
            }
        }
        let of = of.into_iter().filter(|(_, cases)| !cases.is_empty());
        out.extend(of.map(|(function, cases)| Steps {
            function,
            as_written,
            cases,
        }));
    }
    out
}

/// Adds the lines of a step. With a step that has none, nobody knows all of them.
fn add_lines(into: &mut Option<BTreeMap<String, BTreeSet<u32>>>, ran: Option<&RanLines>) {
    let Some(ran) = ran else {
        *into = None;
        return;
    };
    if let Some(into) = into {
        for (file, lines) in ran {
            into.entry(file.clone()).or_default().extend(lines);
        }
    }
}

/// Adds the types that explain each thing, once each: an equal type counts once.
fn add_seen(
    into: &mut IndexMap<Thing, Vec<usize>>,
    judged: &IndexMap<Thing, Vec<usize>>,
    types: &[Found],
) {
    for (thing, by) in judged {
        let list = into.entry(thing.clone()).or_default();
        for &t in by {
            if !list.iter().any(|&u| types[u] == types[t]) {
                list.push(t);
            }
        }
    }
}

/// Each of the private functions `ids` with a type that explains `thing`, on a line that ran.
fn of_private(
    types: &[Found],
    ids: &[&str],
    thing: &Thing,
    ran: Option<&RanLines>,
) -> Vec<(String, IndexMap<Thing, Vec<usize>>)> {
    let judged = ids.iter().map(|id| {
        let its = (0..types.len()).filter(|&t| types[t].functions.iter().any(|f| f == id));
        let its: Vec<usize> = its.collect();
        let (judged, _) = judge(types, &its, std::slice::from_ref(thing), ran);
        (id.to_string(), judged)
    });
    judged.filter(|(_, by)| !by[thing].is_empty()).collect()
}

/// The calls of a step that are also of other functions, by function, with the lines and
/// the [`Step::not_own`] of that step.
type Moved = (IndexMap<String, Vec<String>>, Option<RanLines>, Vec<String>);

/// The calls of a step that are also of another function: the one of the worker whose
/// handler made them. A step loses no call: the SDKs run a call to an own function in
/// the process, so the record does not show whether the function of the case made the
/// caller run.
fn by_caller(
    step: &Step,
    own: &[String],
    mine: &impl Fn(&str) -> bool,
) -> IndexMap<String, Vec<String>> {
    let mut out: IndexMap<String, Vec<String>> = IndexMap::new();
    for call in &step.called_by {
        if let Some(caller) = call.caller_function.as_deref()
            && mine(caller)
            && !own.iter().any(|f| f == caller)
        {
            out.entry(caller.into())
                .or_default()
                .push(call.function_id.clone());
        }
    }
    out
}

/// The things that no type explains.
fn unexplained_of(judged: &IndexMap<Thing, Vec<usize>>) -> impl Iterator<Item = &Thing> {
    judged
        .iter()
        .filter(|(_, by)| by.is_empty())
        .map(|(thing, _)| thing)
}

/// The functions of the target that are not private and that have no type and no call in the code.
fn told_of(plan: &Plan, catalog: &IndexMap<String, Json>) -> BTreeMap<String, Told> {
    let ids = plan.handlers.iter().flatten().map(|(id, _)| id);
    let ids = ids.filter(|id| !is_private(catalog, id) && does(id, &plan.project).is_empty());
    ids.map(|id| (id.clone(), Told::default())).collect()
}

/// Adds the step of a case of `function_id` to each function of [`told_of`]. `effects`: the step
/// saw more than calls, or a thing that nobody explains. `is_case`: the case ran as it is written.
fn add_told(
    told: &mut BTreeMap<String, Told>,
    plan: &Plan,
    function_id: &str,
    step: &Step,
    effects: bool,
    is_case: bool,
) {
    let Some(snapshot) = &step.snapshot else {
        return;
    };
    for (id, told) in told {
        let is_own = id == function_id;
        let shows = is_own || !effects;
        let into = [
            (!shows).then_some(&mut told.lines),
            (shows && is_case && step.ok).then_some(&mut told.shown),
            (is_own && is_case && !step.ok && !step.refused).then_some(&mut told.failed),
            step.ok.then_some(&mut told.passed),
        ];
        let spans = plan.handlers.iter().flat_map(|of| of.get(id));
        let spans: Vec<_> = spans.flatten().collect();
        for into in into.into_iter().flatten() {
            for (file, first, last) in &spans {
                let is_code = |n: &u32| !plan.no_code.get(file).is_some_and(|of| of.contains(n));
                let is_in = |n: &u32| (*first..=*last).contains(&(*n as usize));
                let lines = snapshot.last.get(file).into_iter().flatten().copied();
                let lines = lines.filter(|n| is_in(n) && is_code(n));
                into.entry(file.clone()).or_default().extend(lines);
            }
        }
    }
}

/// What explains the things of a step.
struct Explained {
    /// Of each thing, the types on a line that ran: of the functions that the case can run, and of the
    /// private ones that they call.
    judged: IndexMap<Thing, Vec<usize>>,
    /// The types of the functions whose line ran.
    active: Vec<usize>,
    /// What only a private function explains.
    of_private: Vec<(String, IndexMap<Thing, Vec<usize>>)>,
}

/// `own`: the types of the functions that the case can run. `ran_too`: the private ones that ran for
/// them. The type of such a one also explains a thing: the function of the case has it in its chain.
fn explain(
    types: &[Found],
    own: &[usize],
    seen: &[Thing],
    ran: Option<&RanLines>,
    ran_too: &[&str],
    no_count: &BTreeSet<usize>,
) -> Explained {
    let (mut judged, active) = judge(types, own, seen, ran);
    let mut all = Vec::new();
    for (thing, by) in &mut judged {
        if !by.is_empty() || matches!(thing, Thing::Call(_)) {
            continue;
        }
        for (id, its) in of_private(types, ran_too, thing, ran) {
            by.extend(&its[thing]);
            all.push((id, its));
        }
    }
    // Last: a line that ran, also one of a private function, is no doubt.
    explain_in_doubt(types, own, &mut judged, no_count);
    Explained {
        judged,
        active,
        of_private: all,
    }
}

/// The functions that a case can run: its own one, or the targets of the observers of a function of
/// another worker.
///
/// ```text
/// the type of a target, on a line that ran, explains a thing   it is of this target only
/// no type explains it                                          it is of each target that can have run
/// ```
///
/// A call stays with each one: it needs no type.
struct Targets<'a> {
    types: &'a [Found],
    /// Each one with the private functions that it calls.
    calls: BTreeMap<String, BTreeSet<String>>,
}

impl<'a> Targets<'a> {
    fn new(
        plan: &'a Plan,
        ids: &BTreeSet<String>,
        is_private: impl Fn(&str) -> bool,
    ) -> Targets<'a> {
        let of = |id: &String| {
            let mut calls = does_call(std::slice::from_ref(id), &plan.project);
            calls.retain(|id| is_private(id));
            (id.clone(), calls)
        };
        Targets {
            types: &plan.types,
            calls: ids.iter().map(of).collect(),
        }
    }

    fn explains(&self, id: &str, t: usize) -> bool {
        let calls = self.calls.get(id);
        let mut of = self.types[t].functions.iter();
        of.any(|f| f == id || calls.is_some_and(|calls| calls.contains(f)))
    }

    /// Whether only the type of another one explains the thing.
    fn is_of_another(&self, id: &str, thing: &Thing, by: &[usize]) -> bool {
        let is_call = matches!(thing, Thing::Call(_));
        !is_call && !by.is_empty() && !by.iter().any(|&t| self.explains(id, t))
    }

    /// What a step did, for one of them.
    fn of(&self, id: &str, judged: &IndexMap<Thing, Vec<usize>>) -> IndexMap<Thing, Vec<usize>> {
        let mut its = judged.clone();
        its.retain(|thing, by| !self.is_of_another(id, thing, by));
        for (_, by) in its
            .iter_mut()
            .filter(|(thing, _)| !matches!(thing, Thing::Call(_)))
        {
            by.retain(|&t| self.explains(id, t));
        }
        its
    }
}

/// Runs the cases of the target. A case with mocks runs two times: without
/// them, then with them; the difference is what the mocks made run.
pub async fn run_cases<D: Driver>(plan: &Plan, driver: &mut D) -> Result<RunResult, RunError> {
    let types = &plan.types;
    let mut started = driver.start().await?;
    let mine = started.mine.clone();
    no_own_mock(plan, |id| mine.contains(id))?;
    let mut loose = Loose::of_start(&mut started.step);
    let is_mine = |id: &str| mine.contains(id);
    let start_types: Vec<usize> = (0..types.len())
        .filter(|&t| types[t].functions.iter().any(|f| f == START))
        .collect();
    let ran = started.step.snapshot.as_ref().map(|s| &s.last);
    let no_count = started.step.snapshot.as_ref();
    let no_count = no_count.map(|start| with_no_count(types, ran, &start.total));
    let no_count = no_count.unwrap_or_default();
    // What a function did against its own types.
    let judge_own = |own: &[usize], seen: &[Thing], ran: Option<&RanLines>| {
        judge_in_doubt(types, own, seen, ran, &no_count)
    };
    let seen = seen_of(&started.step, &is_mine);
    let own_at_start = in_process(plan, &started.step, None);
    let silent = shared::silent_server(&started.step);
    let silent = silent.map(|thing| driver.hidden().thing(&thing).text());
    let mut shown = vec![Shown {
        lines: shared::lines_of(&started.step),
        off: shared::off_of(&started.step),
        uses: uses_of(
            None,
            &started.step,
            &seen,
            types,
            &no_count,
            &own_at_start,
            &plan.sites,
        ),
        no_answer: silent.is_some(),
        silent,
        to_nobody: shared::to_nobody(&started.step),
        called: shared::called(&started.step),
        answered: shared::answered(&started.step, &seen, types),
        ..Shown::default()
    }];
    let (judged, active) = judge_own(&start_types, &seen, ran);
    let mut databases = Databases::default();
    databases.add(types, &started.step.databases, &judged);
    let mut copies: Vec<Moved> = vec![(
        by_caller(&started.step, &[], &is_mine),
        ran.cloned(),
        started.step.not_own.clone(),
    )];
    let the_start = [START.to_string()];
    let mut absent = absent_of(&started.step, &the_start, None, &is_mine);
    let mut reached: BTreeSet<String> = started.step.reached.iter().cloned().collect();
    let mut touched: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let at_start = ran.map(|ran| made_by(&plan.observing, ran));
    let mut made = BTreeMap::from([(START.to_string(), at_start.unwrap_or_default())]);
    let mut last_keys: Vec<String> = Vec::new();
    let mut start = Start {
        unexplained: unexplained_of(&judged).cloned().collect(),
        seen: judged,
        ran: active.into_iter().collect(),
        lines: ran.cloned(),
        files: started
            .step
            .snapshot
            .as_ref()
            .map_or_else(BTreeMap::new, |s| s.total.clone()),
        refused: false,
        databases,
    };
    let catalog = driver.catalog(&mine).await?;
    let mut private = Private::new(plan, &catalog, &started.step);
    let mut bare = told_of(plan, &catalog);
    let all_types: Vec<usize> = (0..types.len()).collect();
    let mut engine = started.step.engine.clone();
    let mut refused_warnings: Vec<String> = Vec::new();
    let mut not_run: BTreeSet<String> = BTreeSet::new();
    let mut passed: BTreeSet<String> = BTreeSet::new();
    let mut good: BTreeSet<usize> = BTreeSet::new();
    let mut codes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut failed: BTreeMap<String, String> = BTreeMap::new();
    let mut not_planned: BTreeSet<String> = BTreeSet::new();
    let mut failed_clean: BTreeMap<String, String> = BTreeMap::new();
    let mut unproved: BTreeMap<String, BTreeMap<u32, String>> = BTreeMap::new();
    let mut proved: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    for (file, lines) in start.lines.iter().flatten() {
        proved.insert(file.clone(), lines.iter().copied().collect());
    }
    let mut after_start = Some(BTreeMap::new());
    let mut faults = Record::default();
    let mut no_answer: Vec<(String, String)> = Vec::new();
    let mut beside: BTreeMap<String, SlowCase> = BTreeMap::new();
    let [mut with_case, mut case_ran] = [BTreeSet::new(), BTreeSet::new()];

    let mut ran_with: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut tables_with: BTreeMap<&str, Databases> = BTreeMap::new();
    let mut untyped_tables: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut seen_with: BTreeMap<String, IndexMap<Thing, Vec<usize>>> = BTreeMap::new();

    let mut functions: IndexMap<String, Function> = IndexMap::new();
    let mut lines_of: BTreeMap<String, BTreeMap<String, BTreeSet<u32>>> = BTreeMap::new();
    let mut total: Option<BTreeMap<String, FileTotal>> = None;
    // The mocks that answered and the lines, of each case that runs again without its mocks.
    let mut with_mocks_of: BTreeMap<usize, (Vec<usize>, Option<RanLines>)> = BTreeMap::new();
    // A case can call a function of another worker that the target observes: what runs here is the
    // target of its observer. The second: all the ones that an observer calls. With no observer of
    // the function, the case is of all of them.
    let keys_of = |function_id: &str| -> (Vec<String>, Vec<String>) {
        if mine.contains(function_id) || plan.observing.is_empty() {
            let itself = vec![function_id.to_string()];
            return (itself.clone(), itself);
        }
        let targets = |of: Option<&str>| -> Vec<String> {
            let observers = plan.observing.iter();
            let observers = observers.filter(|o| of.is_none_or(|of| o.source == of));
            let targets: BTreeSet<String> = observers.map(|o| o.target.clone()).collect();
            targets.into_iter().collect()
        };
        let (its, all) = (targets(Some(function_id)), targets(None));
        (if its.is_empty() { all.clone() } else { its }, all)
    };
    for steps in in_order(plan) {
        let function_id = steps.function;
        let (keys, all) = keys_of(function_id);
        let observed = keys.len() != 1 || keys[0] != function_id;
        let mut can_run: BTreeSet<String> = all.into_iter().collect();
        if !mine.contains(function_id) {
            can_run.extend(plan.unread_sources.iter().cloned());
        }
        let targets = Targets::new(plan, &can_run, |id| is_private(&catalog, id));
        // The ones that its cases say something of: only the targets of an observer of this
        // function get its event.
        let of_it = plan.observing.iter().filter(|o| o.source == function_id);
        let mut about: Vec<String> = of_it.map(|o| o.target.clone()).collect();
        if !observed || about.is_empty() {
            about = vec![function_id.to_string()];
        }
        let own: Vec<usize> = (0..types.len())
            .filter(|&t| can_run.iter().any(|id| types[t].functions.contains(id)))
            .collect();
        with_case.extend(keys.iter().cloned());
        let calls = does_call(&about, &plan.project);
        let mut data = Function {
            cases: if steps.as_written {
                steps.cases.len()
            } else {
                0
            },
            ..Function::default()
        };
        let mut ran_all: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        // What the steps did, for each one that can have run in them.
        let mut data_of: IndexMap<String, Function> = IndexMap::new();
        for at in steps.cases {
            let case = &plan.cases[at];
            let shown_case = plan.shown_case(&case.name);
            let given = &case.mocks;
            let with_mocks = steps.as_written && !given.is_empty();
            let mut step = driver
                .call(Run {
                    function: function_id,
                    case,
                    with_mocks,
                    observed,
                })
                .await?;
            let of_case = format!("{function_id}, case {shown_case}");
            let of = (!step.refused).then_some(of_case.as_str());
            loose.take(&mut step, of);
            for second in &mut step.second {
                loose.take(&mut second.step, Some(&of_case));
            }
            if !step.refused {
                // The engine sends no event to a private target.
                let ran = |id: &&String| *id == function_id || !is_private(&catalog, id);
                case_ran.extend(keys.iter().filter(ran).cloned());
            }
            // The engine refused the call: what the step saw is not of the function. It
            // stays on one that the list has as public.
            let refused = step.refused && is_private(&catalog, function_id);
            // The function of the case gets its calls here, also of a refused step.
            let own_keys: Vec<String> = if refused {
                vec![function_id.to_string()]
            } else {
                let case_of = std::iter::once(function_id.to_string());
                keys.iter().cloned().chain(case_of).collect()
            };
            copies.push((
                by_caller(&step, &own_keys, &is_mine),
                step.snapshot.as_ref().map(|s| s.last.clone()),
                step.not_own.clone(),
            ));
            reached.extend(step.reached.iter().cloned());
            for second in &step.second {
                reached.insert(second.function.clone());
                reached.extend(second.step.reached.iter().cloned());
            }
            let mut in_step = BTreeSet::new();
            if let Some(snapshot) = &step.snapshot {
                in_step = touched_by(plan, &snapshot.last, &is_mine);
                touched
                    .entry(function_id.to_string())
                    .or_default()
                    .extend(in_step.iter().cloned());
                made.entry(function_id.to_string())
                    .or_default()
                    .extend(made_by(&plan.observing, &snapshot.last));
            }
            // The other ones that can have run: the target of an observer of a target, or of a function
            // that one called. With no lines, each one.
            let has_code = |id: &String| {
                let of = plan.handlers.as_ref().and_then(|handlers| handlers.get(id));
                step.snapshot.is_some() && of.is_some_and(|of| !of.is_empty())
            };
            let others = can_run.iter().filter(|id| {
                !keys.contains(id) && is_mine(id) && (in_step.contains(*id) || !has_code(id))
            });
            let who: Vec<String> = keys.iter().chain(others).cloned().collect();
            let others = &who[keys.len()..];
            let (of, in_refused) = if refused {
                (&the_start[..], Some((function_id, shown_case.as_str())))
            } else {
                (&who[..], None)
            };
            absent.extend(absent_of(&step, of, in_refused, &is_mine));
            // Also of a refused step: the answer does not say `false` then.
            let ended = !step.ok
                && (step.found.iter().any(|f| f.action == "refused")
                    || step.requests.iter().any(|r| r.mock.is_none()));
            data.stopped |= ended;
            for call in &step.engine {
                if !engine.contains(call) {
                    engine.push(call.clone());
                }
            }
            let seen = seen_of(&step, &is_mine);
            let ran = step.snapshot.as_ref().map(|s| s.last.clone());
            let (whose, active) = judge(types, &all_types, &seen, ran.as_ref());
            // For a private function, a second call is as the rest of the case.
            let of_second: Vec<Thing> = step
                .second
                .iter()
                .flat_map(|second| seen_of(&second.step, &is_mine))
                .collect();
            let ran_too = private.ran_for(&step, &calls);
            if let Some(slow) = &step.beside {
                let slow = SlowCase {
                    function: slow.function.clone(),
                    case: plan.shown_case(&slow.case),
                };
                let private = ran_too.iter().map(|id| id.to_string());
                let called = step.second.iter().map(|second| second.function.clone());
                for id in who.iter().cloned().chain(private).chain(called) {
                    beside.entry(id).or_insert_with(|| slow.clone());
                }
            }
            let explained = explain(types, &own, &seen, ran.as_ref(), &ran_too, &no_count);
            // With a thing that only another target explains, a line of this one can have done it too.
            let (in_second, _) = judge_own(&own, &of_second, ran.as_ref());
            let has_other = |id: &&String| {
                let mut all = explained.judged.iter().chain(&in_second);
                all.any(|(thing, by)| targets.is_of_another(id, thing, by))
            };
            let not_clear: BTreeSet<String> = keys.iter().filter(has_other).cloned().collect();
            // Without its mocks, a case can break a client, and what it does then is less.
            let is_alone = steps.as_written && step.beside.is_none();
            let own_ran = in_process(plan, &step, Some(function_id));
            let uses = is_alone.then(|| {
                let case = Some(case);
                uses_of(case, &step, &seen, types, &no_count, &own_ran, &plan.sites)
            });
            let uses = uses.flatten();
            // What a refused step did is of no function here: its handler did not run.
            let its = if refused { &[][..] } else { &about[..] };
            if plan.written {
                // Each line of the step can have done it.
                let of_second = |second: &Second| {
                    let seen = seen_of(&second.step, &is_mine);
                    let step = Step {
                        snapshot: step.snapshot.clone(),
                        reached: [&step.reached[..], &second.step.reached].concat(),
                        ..second.step.clone()
                    };
                    let own_ran = in_process(plan, &step, Some(function_id));
                    uses_of(None, &step, &seen, types, &no_count, &own_ran, &plan.sites)
                };
                let of_called: Option<Vec<_>> = step.second.iter().map(of_second).collect();
                let uses = Uses {
                    called: of_called.map(|each| each.into_iter().flatten().collect()),
                    step: uses,
                };
                faults.add(
                    (its, &not_clear),
                    (case, &shown_case),
                    &step,
                    types,
                    &active,
                    uses,
                );
            } else {
                let clear = about
                    .iter()
                    .filter(|id| !refused && !not_clear.contains(*id));
                let silent = shared::silent_server(&step);
                let silent = silent.map(|thing| driver.hidden().thing(&thing).text());
                shown.push(Shown {
                    functions: clear.cloned().collect(),
                    private: shared::of_private(
                        private.own_lines(&step, &calls),
                        &step,
                        &seen,
                        &own_ran,
                        plan,
                    ),
                    bare: private.bare_of(&step, &calls),
                    case: Some(match step.refused {
                        true => format!("{shown_case} of {function_id}, which the engine refused"),
                        false => format!("{shown_case} of {function_id}"),
                    }),
                    lines: shared::lines_of(&step),
                    off: shared::off_of(&step),
                    uses,
                    no_answer: !steps.as_written && !step.ok || silent.is_some(),
                    silent,
                    to_nobody: shared::to_nobody(&step),
                    called: shared::called(&step),
                    answered: shared::answered(&step, &seen, types),
                });
            }
            faults.add_calls(&step, its);
            for note in &step.happened.notes {
                let warning = format!("{function_id}, case {shown_case}: {note}");
                if !data.warnings.contains(&warning) {
                    data.warnings.push(warning);
                }
            }
            // Also of a refused step.
            if steps.as_written {
                for what in case.faults.missing(&step.happened) {
                    let warning = format!("{function_id}, case {shown_case}: {what}.");
                    data.warnings.push(warning);
                }
                for what in case.faults.not_done(&step.happened) {
                    let text = format!("{function_id}, case {shown_case}: {what}");
                    faults.error(&[function_id], text);
                }
                if with_mocks && !plan.written {
                    with_mocks_of.insert(at, (step.used.clone(), ran.clone()));
                } else if case.has_error_answer() {
                    let (warned, _) = gain_of(given, &step.used, None, None);
                    let of_case = |w| format!("{function_id}, case {shown_case}: {w}");
                    data.warnings.extend(warned.into_iter().map(of_case));
                    let sums = data.mocks.get_or_insert_with(MockSums::default);
                    sums.given += given.len();
                    sums.used += step.used.len();
                }
            } else if let Some((used, after)) = with_mocks_of.remove(&at) {
                let (warned, new) = gain_of(given, &used, ran.as_ref(), after.as_ref());
                let of_case = |w| format!("{function_id}, case {shown_case}: {w}");
                data.warnings.extend(warned.into_iter().map(of_case));
                let sums = data.mocks.get_or_insert_with(MockSums::default);
                sums.given += given.len();
                sums.used += used.len();
                for (file, numbers) in new {
                    sums.new_lines.entry(file).or_default().extend(numbers);
                }
            }
            let (whose_second, _) = judge(types, &all_types, &of_second, ran.as_ref());
            let typed = unexplained_of(&whose)
                .chain(unexplained_of(&whose_second))
                .all(|thing| matches!(thing, Thing::Call(_)));
            let mut nobody = step.engine.iter().filter(|call| call.nobody);
            let with_caller = step.calls.len() == step.called_by.len()
                && nobody.all(|call| call.caller_function.is_some());
            let databases = step.second.iter().flat_map(|second| &second.step.databases);
            let told = step.databases.iter().chain(databases).all(|db| db.complete);
            // The step without the mocks of a case says nothing of its end: it can fail as
            // planned, or pass before it needs them.
            let is_case = steps.as_written;
            let clear = typed && with_caller && told;
            let effects = seen
                .iter()
                .chain(&of_second)
                .any(|thing| !matches!(thing, Thing::Call(_)));
            private.add(&step, &calls, clear, effects, is_case && step.ok);
            // A refused case shows nothing, but another call can run a line at that time.
            let effects = effects || !clear;
            add_told(&mut bare, plan, function_id, &step, effects, is_case);
            add_lines(&mut after_start, step.snapshot.as_ref().map(|s| &s.last));
            for (file, lines) in step.snapshot.iter().flat_map(|s| &s.last) {
                if is_case || step.ok || step.refused {
                    proved.entry(file.clone()).or_default().extend(lines);
                } else {
                    let of = unproved.entry(file.clone()).or_default();
                    for line in lines {
                        of.entry(*line).or_insert_with(|| shown_case.clone());
                    }
                }
            }
            if is_case && !step.refused {
                let planned = case.expect.as_ref().filter(|_| !case.cleaned);
                let differs = planned.and_then(|planned| planned.differs(step.error.as_deref()));
                if differs.is_none() && (step.ok || planned.is_some()) {
                    passed.extend(about.iter().cloned());
                    good.extend(step.ok.then_some(at));
                    // An error that an observer gets is not the one of the function of the case.
                    let code = step.error.as_deref().and_then(code_in);
                    if let Some(code) = code.filter(|_| planned.is_some() && !observed) {
                        let of = codes.entry(function_id.to_string()).or_default();
                        of.insert(code.to_string());
                    }
                } else if case.cleaned {
                    let error = step.error.as_deref().unwrap_or("an error");
                    let ended = format!(
                        "the case {shown_case} ended with {error} in its run without a fault"
                    );
                    for id in &about {
                        let first = failed_clean.entry(id.clone());
                        first.or_insert_with(|| ended.clone());
                    }
                } else {
                    let error = differs
                        .as_deref()
                        .or(step.error.as_deref())
                        .unwrap_or("an error");
                    let ended = format!("the case {shown_case} ended with {error}");
                    if !case.breaks() && !error.starts_with(NO_VALUE) {
                        not_planned.extend(about.iter().cloned());
                    }
                    for id in &about {
                        if [NO_ANSWER, TOO_LARGE].contains(&error) || error.starts_with(NO_VALUE) {
                            no_answer.push((id.clone(), ended.clone()));
                        }
                        failed.entry(id.clone()).or_insert_with(|| ended.clone());
                    }
                }
            }
            if let Some(snapshot) = &step.snapshot {
                total = Some(snapshot.total.clone());
                // Also of a refused step: they are no lines of the start, and a
                // function whose line ran only here did not run it.
                for (file, numbers) in &snapshot.last {
                    ran_all.entry(file.clone()).or_default().extend(numbers);
                }
            }
            if refused {
                not_run.insert(function_id.to_string());
                // Also the types of the function: it can run in the background
                // while the engine refuses its call.
                let both: Vec<usize> = start_types.iter().chain(&own).copied().collect();
                let (mut judged, active) = judge_own(&both, &seen, ran.as_ref());
                // What only a type of the function explains is in its item, and must not
                // explain the same thing of the start step.
                judged.retain(|_, by| {
                    let explained = !by.is_empty();
                    by.retain(|t| start_types.contains(t));
                    !explained || !by.is_empty()
                });
                for thing in unexplained_of(&judged) {
                    if !start.unexplained.contains(thing) {
                        start.unexplained.push(thing.clone());
                    }
                }
                start.databases.add(types, &step.databases, &judged);
                add_seen(&mut start.seen, &judged, types);
                start.ran.extend(active);
                let hidden = driver.hidden();
                for thing in &seen {
                    let warning = of_the_start(function_id, &shown_case, &hidden.thing(thing));
                    if !refused_warnings.contains(&warning) {
                        refused_warnings.push(warning);
                    }
                }
                // Its own calls in the step stay its items.
                let itself = step
                    .called_by
                    .iter()
                    .filter(|c| c.caller_function.as_deref() == Some(function_id))
                    .map(|c| c.function_id.clone())
                    .collect();
                let itself = Step {
                    calls: itself,
                    not_own: step.not_own.clone(),
                    ..Step::default()
                };
                let (judged, active) = judge_own(&own, &seen_of(&itself, &is_mine), ran.as_ref());
                let into = data_of.entry(function_id.to_string()).or_default();
                add_seen(&mut into.seen, &judged, types);
                data.ran.extend(active);
                continue;
            }
            let Explained {
                judged,
                active,
                of_private: by_private,
            } = explained;
            // The database does not say which function of the case used a table. So the case
            // shows it for a private function that it ran too, when its type is on a line that
            // ran. Only a case that passes, with each statement explained.
            let shows = told && step.ok && is_case;
            for (id, judged) in by_private.into_iter().filter(|_| shows) {
                add_seen(seen_with.entry(id).or_default(), &judged, types);
            }
            data.databases.add(types, &step.databases, &judged);
            for id in &who {
                let into = data_of.entry(id.clone()).or_default();
                let of_it = targets.of(id, &judged);
                add_seen(&mut into.seen, &of_it, types);
                if others.contains(id) {
                    into.databases.add(types, &step.databases, &of_it);
                    into.ran
                        .extend(active.iter().filter(|&&t| targets.explains(id, t)));
                }
            }
            data.ran.extend(active);
            // The case calls it, and an observer can call it too.
            if !plan.observing.iter().any(|o| o.target == function_id) {
                in_step.remove(function_id);
            }
            let hidden = driver.hidden();
            for &id in &ran_too {
                let with = ran_with.entry(id.to_string()).or_default();
                with.extend(in_step.iter().cloned());
                let its: Vec<usize> = (0..types.len())
                    .filter(|&t| types[t].functions.iter().any(|f| f == id))
                    .collect();
                if shows && !its.is_empty() {
                    let (judged, _) = judge(types, &its, &seen, ran.as_ref());
                    let tables = tables_with.entry(id).or_default();
                    tables.add(types, &step.databases, &judged);
                }
                let has_type =
                    |thing: &Thing| its.iter().any(|&t| covers(types[t].effect.as_ref(), thing));
                let tables = seen.iter().chain(&of_second);
                let tables = tables.filter(|t| matches!(t, Thing::Table { .. }));
                let untyped = tables.filter(|thing| !has_type(thing));
                let untyped = untyped.map(|thing| hidden.thing(thing).text());
                let into = untyped_tables.entry(id.to_string()).or_default();
                into.extend(untyped);
            }
            // Also the private functions that only the called function calls.
            let ran_in_both = |function: &String| {
                let its = does_call(std::slice::from_ref(function), &plan.project);
                private.ran_for(&step, &(&calls | &its))
            };
            for Second {
                function,
                step,
                did_not_end,
            } in &step.second
            {
                if *did_not_end {
                    let error = step.error.as_deref();
                    faults.did_not_end(function_id, function, &shown_case, error);
                } else if !step.ok {
                    let error = step.error.as_deref().unwrap_or("an error");
                    data.warnings.push(format!(
                        "{function_id}, case {shown_case}: the call of {function} during it \
                         ended with {error}."
                    ));
                }
                if !is_mine(function) {
                    continue;
                }
                let ran_too = ran_in_both(function);
                let second_ok = step.ok;
                // What the worker does then is of the called function and of the one of the
                // case: a type of one explains it. With none, it is an ERROR of both.
                let seen = seen_of(step, &is_mine);
                let its: Vec<usize> = (0..types.len())
                    .filter(|&t| types[t].functions.contains(function))
                    .collect();
                let both: BTreeSet<usize> = own.iter().chain(&its).copied().collect();
                let both: Vec<usize> = both.into_iter().collect();
                let (mut judged, active) = judge_own(&both, &seen, ran.as_ref());
                // Also a type of a private function that the case ran.
                let mut by_private = Vec::new();
                let nobody = judged.iter_mut().filter(|(_, by)| by.is_empty());
                for (thing, by) in nobody.filter(|(thing, _)| !matches!(thing, Thing::Call(_))) {
                    let of_private = of_private(types, &ran_too, thing, ran.as_ref());
                    by.extend(of_private.iter().flat_map(|(_, judged)| &judged[thing]));
                    by_private.extend(of_private);
                }
                // The type of a private function is of each side that calls it: else the
                // thing that only it explains is in no list.
                let with_chain = |side: &[usize], calls: &BTreeSet<String>| -> Vec<usize> {
                    let in_chain = |f: &String| calls.contains(f) && ran_too.contains(&f.as_str());
                    let chain =
                        (0..types.len()).filter(|&t| types[t].functions.iter().any(in_chain));
                    side.iter().copied().chain(chain).collect()
                };
                let of_case_types = with_chain(&own, &calls);
                let of_called = with_chain(
                    &its,
                    &does_call(std::slice::from_ref(function), &plan.project),
                );
                let of = |its: &[usize]| {
                    let mut judged = judged.clone();
                    judged.retain(|_, by| {
                        let nobody = by.is_empty();
                        by.retain(|t| its.contains(t));
                        nobody || !by.is_empty()
                    });
                    let ran = active.iter().copied().filter(|t| its.contains(t));
                    (judged, ran.collect::<Vec<_>>())
                };
                let (of_case, _) = of(&of_case_types);
                // Also what the database cannot say, and the unclear use of a service.
                data.databases.add(types, &step.databases, &of_case);
                for id in &who {
                    let into = data_of.entry(id.clone()).or_default();
                    let of_it = targets.of(id, &of_case);
                    add_seen(&mut into.seen, &of_it, types);
                    if others.contains(id) {
                        into.databases.add(types, &step.databases, &of_it);
                    }
                }
                if shows && second_ok {
                    for (id, judged) in by_private {
                        add_seen(seen_with.entry(id).or_default(), &judged, types);
                    }
                }
                let (other, ran_too) = of(&of_called);
                let into = functions.entry(function.clone()).or_default();
                add_seen(&mut into.seen, &other, types);
                into.databases.add(types, &step.databases, &other);
                into.ran.extend(ran_too);
                let of_it = [function.clone()];
                absent.extend(absent_of(step, &of_it, None, &is_mine));
                let lines = ran.clone();
                copies.push((
                    by_caller(step, &of_it, &is_mine),
                    lines,
                    step.not_own.clone(),
                ));
                for call in &step.engine {
                    if !engine.contains(call) {
                        engine.push(call.clone());
                    }
                }
            }
        }
        // After the cases of the function: no mock stays.
        driver.clear_mocks().await?;
        data.lines = ran_all
            .iter()
            .map(|(file, numbers)| (file.clone(), spans(numbers)))
            .collect();
        // No line says which one did the work after the last case.
        can_run.extend(data_of.keys().cloned());
        last_keys = can_run
            .into_iter()
            .filter(|id| is_mine(id) || keys.contains(id))
            .collect();
        for key in keys {
            let into = functions.entry(key.clone()).or_default();
            into.cases += data.cases;
            into.stopped |= data.stopped;
            into.ran.extend(data.ran.iter().copied());
            let lines = lines_of.entry(key.clone()).or_default();
            for (file, numbers) in &ran_all {
                lines.entry(file.clone()).or_default().extend(numbers);
            }
            into.lines = lines.iter().map(|(f, n)| (f.clone(), spans(n))).collect();
            into.warnings.extend(data.warnings.iter().cloned());
            into.databases.merge(&data.databases);
            if let Some(mocks) = &data.mocks {
                let sums = into.mocks.get_or_insert_with(MockSums::default);
                sums.given += mocks.given;
                sums.used += mocks.used;
                for (file, numbers) in &mocks.new_lines {
                    sums.new_lines
                        .entry(file.clone())
                        .or_default()
                        .extend(numbers);
                }
            }
        }
        for (id, of) in data_of {
            let into = functions.entry(id).or_default();
            add_seen(&mut into.seen, &of.seen, types);
            into.ran.extend(of.ran);
            into.databases.merge(&of.databases);
        }
    }
    // One with no mocks has no step in this run.
    for case in plan.cases.iter().filter(|case| case.left_out) {
        for key in keys_of(&case.function).0 {
            functions.entry(key).or_default().left_out += 1;
        }
    }
    for (file, lines) in &mut unproved {
        let proved = proved.get(file);
        lines.retain(|line, _| !proved.is_some_and(|lines| lines.contains(line)));
    }
    // First: the databases answer for a time more, and the worker can go on with its work.
    let late = Step {
        databases: driver.databases_left().await?,
        ..Step::default()
    };
    let lines_left = driver.lines_left().await;
    add_lines(&mut after_start, lines_left.as_ref());
    // At the end, so a client that the worker made at a call counts too.
    start.refused = driver.refused().await?;
    // The calls after the last case are of its function, as the ones between two cases are of
    // the next.
    let mut left = driver.after_last();
    loose.take(
        &mut left,
        (!last_keys.is_empty()).then_some("the work after the last case"),
    );
    reached.extend(left.reached.iter().cloned());
    copies.push((
        by_caller(&left, &last_keys, &is_mine),
        None,
        left.not_own.clone(),
    ));
    let left_seen = seen_of(&left, &is_mine);
    let of = if last_keys.is_empty() {
        &the_start[..]
    } else {
        &last_keys
    };
    absent.extend(absent_of(&left, of, None, &is_mine));
    for key in of {
        let own: Vec<usize> = (0..types.len())
            .filter(|&t| types[t].functions.contains(key))
            .collect();
        let (judged, _) = judge(types, &own, &left_seen, None);
        let seen = match last_keys.is_empty() {
            true => &mut start.seen,
            false => &mut functions.entry(key.clone()).or_default().seen,
        };
        add_seen(seen, &judged, types);
    }
    for (by, ran, not_own) in copies {
        for (function_id, calls) in by {
            let own: Vec<usize> = (0..types.len())
                .filter(|&t| types[t].functions.contains(&function_id))
                .collect();
            let seen = seen_of(
                &Step {
                    calls,
                    not_own: not_own.clone(),
                    ..Step::default()
                },
                &is_mine,
            );
            let (judged, active) = judge_own(&own, &seen, ran.as_ref());
            let into = functions.entry(function_id).or_default();
            for thing in judged.keys() {
                if !into.seen.contains_key(thing) {
                    into.copied.insert(thing.clone());
                }
            }
            add_seen(&mut into.seen, &judged, types);
            into.ran.extend(active);
        }
    }
    for (id, databases) in tables_with {
        let function = functions.entry(id.to_string()).or_default();
        function.databases.merge(&databases);
    }
    for (id, seen) in seen_with {
        add_seen(&mut functions.entry(id).or_default().seen, &seen, types);
    }
    // What the worker did on a database after the last case can be of any function: a type on a
    // line that ran, or that has no count, explains it, else it is an ERROR of all of them, as at
    // the start.
    let ran: BTreeSet<usize> = functions
        .values()
        .flat_map(|function| &function.ran)
        .chain(&start.ran)
        .chain(&no_count)
        .copied()
        .collect();
    let ran: Vec<usize> = ran.into_iter().collect();
    let (judged, _) = judge(types, &ran, &seen_of(&late, &is_mine), None);
    start.databases.add(types, &late.databases, &judged);
    for thing in unexplained_of(&judged) {
        if !start.unexplained.contains(thing) {
            start.unexplained.push(thing.clone());
        }
        start.seen.entry(thing.clone()).or_default();
    }
    for absent in &absent {
        if absent.function != START {
            functions.entry(absent.function.clone()).or_default();
        }
    }
    for call in left.engine {
        if !engine.contains(&call) {
            engine.push(call);
        }
    }
    if let Some(total) = &total {
        for step in &mut shown {
            shared::only_ran(&mut step.lines, total);
        }
        for step in &mut faults.steps {
            shared::only_ran_in_full(&mut step.lines, total);
        }
    }
    let coverage = match (plan.tool, total) {
        (Some(tool), Some(files)) if !files.is_empty() => Some(Coverage { tool, files }),
        _ => None,
    };
    let refused = &(&with_case - &case_ran) & &mine;
    reached.extend(case_ran);
    let of_private = |id: &&str| PrivateRun {
        no_proof: private.no_proof(id),
        doubt: private.doubt.contains_key(id) || private.not_clear.contains(id),
        refused: refused.contains(*id),
        told: Told {
            lines: private.of_bare(&private.lines, id),
            shown: private.of_bare(
                match private.idle.contains(id) {
                    true => &private.lines,
                    false => &private.no_effect,
                },
                id,
            ),
            ..Told::default()
        },
    };
    Ok(RunResult {
        start,
        functions,
        private: private
            .parts
            .keys()
            .map(|id| (id.to_string(), of_private(id)))
            .collect(),
        told: bare,
        proved,
        after_start,
        faults,
        steps: if plan.written { vec![] } else { shown },
        untyped_tables,
        coverage,
        no_case_ran: refused
            .iter()
            .cloned()
            .filter_map(|id| private.no_proof(&id).map(|why| (id, why)))
            .collect(),
        shown: private.shown(),
        ran_with,
        failed,
        not_planned,
        failed_clean,
        passed,
        good,
        errors: codes,
        unproved,
        no_answer,
        beside,
        loose,
        mine,
        catalog,
        engine,
        absent,
        reached,
        touched,
        made,
        refused_warnings,
        not_run,
    })
}

/// The code in the end of a step: `SOLD_OUT` of ``the error `SOLD_OUT` ``.
fn code_in(error: &str) -> Option<&str> {
    error.strip_prefix("the error `")?.strip_suffix('`')
}

/// `[50, 51, 52, 54]` -> `"50-52,54"`.
pub fn spans<'a>(numbers: impl IntoIterator<Item = &'a u32>) -> String {
    let mut sorted: Vec<u32> = numbers.into_iter().copied().collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for n in sorted {
        match out.last_mut() {
            Some(last) if n == last.1 + 1 => last.1 = n,
            _ => out.push((n, n)),
        }
    }
    out.iter()
        .map(|&(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The bytes of the `request` or the `response` of a tcp mock: `{"data": text}`
/// or `{"base64": text}`. Only the count matters here.
fn data_len(part: Option<&Json>) -> usize {
    let part = part.and_then(Json::as_obj);
    if let Some(encoded) = part.and_then(|p| p.get("base64")) {
        let digits = py_str(encoded)
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/'))
            .count();
        return digits * 3 / 4;
    }
    part.and_then(|p| p.get("data"))
        .map_or(0, |data| py_str(data).len())
}

/// One mock in one line: `http carrier.mock:8080 POST /v1/shipments -> 201`.
pub fn mock_text(mock: &Obj) -> String {
    let field = |key: &str| mock.get(key).map(py_str).unwrap_or_else(|| "None".into());
    let part = |key: &str| mock.get(key).and_then(Json::as_obj);
    let asked = part("request");
    let response = part("response");
    match mock.get("type").and_then(Json::as_str) {
        Some("http") => {
            let what: Vec<String> = ["method", "path"]
                .iter()
                .filter_map(|key| asked.and_then(|a| a.get(*key)))
                .filter(|value| value.truthy())
                .map(py_str)
                .collect();
            let what = if what.is_empty() {
                "any request".to_string()
            } else {
                what.join(" ")
            };
            let status = response
                .and_then(|r| r.get("status"))
                .map_or_else(|| "200".to_string(), py_str);
            format!(
                "http {}:{} {what} -> {status}",
                field("host"),
                field("port")
            )
        }
        Some("tcp") => {
            let sends = data_len(mock.get("response"));
            let what = if sends > 0 {
                format!("{sends} bytes")
            } else {
                "accepts".to_string()
            };
            format!("tcp {}:{} -> {what}", field("host"), field("port"))
        }
        Some("function") => {
            let answer = if response.is_some_and(|r| r.contains_key("error")) {
                "error"
            } else {
                "result"
            };
            format!("function {} -> {answer}", field("function"))
        }
        _ => format!("file {}", field("path")),
    }
}

/// What the mocks of a case made run: the warnings, and the lines that ran only
/// with them. `used` has the places of the mocks that answered; `before` and
/// `after` are the lines that ran without the mocks and with them.
pub fn gain_of(
    mocks: &[Obj],
    used: &[usize],
    before: Option<&RanLines>,
    after: Option<&RanLines>,
) -> (Vec<String>, BTreeMap<String, BTreeSet<u32>>) {
    let mut warnings = Vec::new();
    for (index, mock) in mocks.iter().enumerate() {
        // The VM does not see a read: the test cannot tell if the worker read a file mock.
        if mock.get("type").and_then(Json::as_str) == Some("file") {
            continue;
        }
        if !used.contains(&index) {
            warnings.push(format!("the mock {} was not used", mock_text(mock)));
        }
    }
    let (Some(before), Some(after)) = (before, after) else {
        return (warnings, BTreeMap::new());
    };
    let new: BTreeMap<String, BTreeSet<u32>> = after
        .iter()
        .map(|(file, numbers)| {
            let old = before.get(file);
            let fresh = numbers
                .iter()
                .copied()
                .filter(|n| !old.is_some_and(|old| old.contains(n)))
                .collect::<BTreeSet<_>>();
            (file.clone(), fresh)
        })
        .filter(|(_, numbers)| !numbers.is_empty())
        .collect();
    if new.is_empty() {
        warnings.push("the mocks made no new line run".to_string());
    }
    (warnings, new)
}

/// The engine refused a client of the worker: the worker made two clients with one name.
pub fn refused_text(name: &str) -> String {
    format!(
        "the engine refused a client of `{name}`: the worker made two clients with one name. \
         The engine keeps the one that arrives first. The other is dead: its functions are not registered, and its calls fail."
    )
}

/// A warning for each JavaScript `fn` definition whose inferred id the worker
/// did not register: a build tool that renames the function (esbuild without
/// `keepNames`, a minifier) changes the id at run time. A registered id that is
/// the inferred one with a number after it (`orders::create2`) is named.
fn renamed(inferred: &[Inferred], mine: &BTreeSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    for definition in inferred.iter().filter(|d| !mine.contains(&d.id)) {
        let numbered: Vec<&str> = mine
            .iter()
            .filter(|id| {
                id.strip_prefix(definition.id.as_str())
                    .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_digit()))
            })
            .map(String::as_str)
            .collect();
        let registered = if numbered.is_empty() {
            String::new()
        } else {
            format!(" It registered {}.", numbered.join(", "))
        };
        out.push(format!(
            "{}:{}: the worker did not register {}, the id that `fn` infers from the name of the function.{registered} A build tool can rename the function: set `function_id`, or keep the names (`keepNames` in esbuild).",
            definition.file, definition.line, definition.id
        ));
    }
    out
}

/// The warnings on the cases and the calls of observers (`events`) that failed. A function with no
/// case that passed, or with one of `events`, is at most `declared`: the reason goes to `reasons`
/// too. Many cases fail as planned, so a function that has another reason for its grade has none.
fn failed_cases(
    runs: &Runs,
    errors: &[Fault],
    list: &mut Obj,
    reasons: &mut Reasons,
) -> Vec<String> {
    const NO_CLEAN_CASE: &str = "each case of this function has an error answer or a fault";
    const CAN_STOP: &str = "can stop before the function does what it does.";
    let not_called = |why: &str| why.contains(&format!(" ended with {NO_VALUE}"));
    let mut out = Vec::new();
    let (plan, run, events) = (&runs.plan, &runs.run, &runs.events);
    let unproved = unproved_of(runs, list);
    // `why` is the reason, and `more` what it means or what to do.
    let mut note = |id: &str, keeps: bool, why: &str, more: &str| {
        if !refusals::is_confirmed(list, id) {
            return;
        }
        if !keeps {
            refusals::lower(list, &BTreeSet::from([id.to_string()]));
            reasons.entry(id.into()).or_default().push(why.into());
        }
        if !errors.iter().any(|fault| fault.names(id)) {
            let end = match keeps {
                true if not_called(why) => {
                    "The check did not call the function in this case: the other ones say what it does."
                }
                true => {
                    "What it ran counts as run: `confirmed` does not show what the function does after the error."
                }
                false => "At most declared.",
            };
            let more = if more.is_empty() {
                String::new()
            } else {
                format!(" {more}")
            };
            out.push(format!("{id}: {why}.{more} {end}"));
        }
    };
    // A call can be slow only with the fault of its case.
    let written = runs.written.iter().map(|written| &written.run);
    let each = std::iter::once(run).chain(written);
    let mut beside: BTreeMap<&String, &SlowCase> = BTreeMap::new();
    for (id, slow) in each.clone().flat_map(|run| &run.beside) {
        beside.entry(id).or_insert(slow);
    }
    let mut of_errors = Vec::new();
    for (id, SlowCase { function, case }) in beside {
        let why = format!(
            "a call in the case {case} of {function} had no answer at the end of the case, so it could \
             still run in a case that ran this function"
        );
        let to_do = "Give that case a longer `timeout_ms`, or give the case a run of its own.";
        let more = format!("What the check saw then can be of both. {to_do}");
        note(id, false, &why, &more);
        if errors.iter().any(|fault| fault.names(id)) {
            of_errors.push(format!(
                "{id}: {why}. An ERROR of this function can be of that call. {to_do}"
            ));
        }
    }
    // Each one is at most `declared`, and so is a private function that it ran.
    for (id, why) in events {
        let more = format!("A call that fails {CAN_STOP}");
        note(id, false, why, &more);
        // The call can be the one that ran a private function, which stopped too.
        for called in does_call(std::slice::from_ref(id), &plan.project) {
            if run
                .ran_with
                .get(&called)
                .is_some_and(|with| with.contains(id))
            {
                note(&called, false, &format!("{id} calls it, and {why}"), &more);
            }
        }
    }
    for (id, first) in &run.failed {
        if run.passed.contains(id) && !run.not_planned.contains(id) {
            note(id, true, first, "");
        } else if run.passed.contains(id) {
            let more = "When the function must fail so, say it in the case: `\"expect\": {\"error\": true}`, or its code in place of `true`.";
            note(id, false, first, more);
        } else {
            let why = format!("each of its cases failed: {first}");
            let more = match not_called(first) {
                true => "The check did not call the function in this case. Add a case that passes."
                    .into(),
                false => format!("A case that fails {CAN_STOP} Add a case that passes."),
            };
            note(id, false, &why, &more);
        }
    }
    for (id, first) in &run.failed_clean {
        if !run.passed.contains(id) && !run.failed.contains_key(id) {
            let why = format!("{NO_CLEAN_CASE}: {first}");
            note(id, false, &why, "Give it one case that works.");
        }
    }
    for id in run.functions.keys() {
        // The other ones have their reason: see `no_case_ran`.
        let is_judged = [&run.passed, &run.not_run].iter().any(|of| of.contains(id));
        if !is_judged {
            let why = "no case calls it or a function that its observer watches";
            note(id, false, why, "");
        }
    }
    for (id, (has_item, why)) in &unproved {
        let more = match has_item {
            true => "",
            false => "No effect type and no call says what the function does.",
        };
        note(id, *has_item, why, more);
    }
    out.extend(of_errors);
    for (id, ended) in each.flat_map(|run| &run.no_answer) {
        let has_it = |w: &String| w.starts_with(&format!("{id}: ")) && w.contains(ended);
        if !out.iter().any(has_it) {
            out.push(format!("{id}: {ended}"));
        }
    }
    out
}

/// Puts in the list what the calls after the steps say of each law: `law_tests`. A law that they
/// broke is not one of the function.
fn laws_of(list: &mut Obj, laws: &Laws) {
    let Some(Json::Object(functions)) = list.get_mut("functions") else {
        return;
    };
    for (id, tried) in laws {
        let Some(Json::Object(entry)) = functions.get_mut(id) else {
            continue;
        };
        let is_broken = |law: &Json| {
            let law = law.as_str().and_then(|law| tried.get(law));
            matches!(law, Some(Tried::Broken(_)))
        };
        if let Some(Json::Array(stated)) = entry.get_mut("laws") {
            stated.retain(|law| !is_broken(law));
        }
        let of = tried.iter().filter_map(|(law, tried)| match tried {
            Tried::Broken(_) => None,
            Tried::Kept => Some((law.clone(), "tested".into())),
            Tried::Open(why) => Some((law.clone(), format!("not tested: {why}").into())),
        });
        let of: Obj = of.collect();
        if !of.is_empty() {
            entry.insert("law_tests".into(), of.into());
        }
    }
}

/// The calls of other code in the lines of a function, each with its file. `None`: the scan does not
/// know the ones of a file.
fn calls_out<'a>(plan: &'a Plan, id: &str) -> Option<Vec<(&'a str, &'a Outside)>> {
    let lines = plan.handlers.as_ref()?.get(id)?;
    let mut out = BTreeSet::new();
    for (file, first, last) in lines {
        let (file, calls) = plan.outside.get_key_value(file)?;
        let of = calls
            .iter()
            .filter(|call| (*first..=*last).contains(&(call.line as usize)));
        out.extend(of.map(|call| (file.as_str(), call)));
    }
    Some(out.into_iter().collect())
}

/// What the check takes as true of the code of the libraries: its cases ran the calls, and not each
/// line behind them. A call with an effect type says what it does, and the engine has the calls of
/// the SDK.
fn assumed(plan: &Plan, calls: &[(&str, &Outside)]) -> Option<String> {
    const MOST: usize = 10;
    let is_engine = |file: &str, line: u32| {
        let mut sites = plan.sites.iter();
        sites.any(|site| site.file == file && site.line == line as usize)
    };
    let of = calls
        .iter()
        .filter(|(file, call)| !call.typed && !is_engine(file, call.line));
    let names: BTreeSet<&str> = of.map(|(_, call)| call.what.as_str()).collect();
    let more = names.len().saturating_sub(MOST);
    let shown: Vec<String> = names
        .iter()
        .take(MOST)
        .map(|name| format!("`{name}`"))
        .collect();
    let more = match more {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    (!shown.is_empty()).then(|| {
        format!(
            "other code that it calls does for each input what it did in the cases: {}{more}",
            shown.join(", ")
        )
    })
}

/// Says in the list what the check did to know the effects of each function: its `earned_by`,
/// from which the engine works out the grade by itself.
fn evidence(list: &mut Obj, reasons: &Reasons, plan: &Plan) {
    let handlers = plan.handlers.as_ref();
    let Some(Json::Object(functions)) = list.get_mut("functions") else {
        return;
    };
    for (id, entry) in functions.iter_mut() {
        let Json::Object(entry) = entry else { continue };
        let grade = entry.get("grade").and_then(Json::as_str);
        if grade.is_none() || grade == Some("unknown") {
            continue;
        }
        let is_whole = grade == Some("confirmed");
        let count = |key: &str| {
            entry
                .get(key)
                .and_then(Json::as_obj)
                .map_or(0, |of| of.len())
        };
        let mut gaps: IndexSet<String> = reasons.get(id).into_iter().flatten().cloned().collect();
        gaps.extend(super::list::not_seen_of(entry));
        let not_seen = entry.get("not_seen").and_then(Json::as_array);
        gaps.extend(not_seen.into_iter().flatten().map(py_str));
        let missing = entry.get("not_reached").and_then(Json::as_obj);
        for (file, lines) in missing.into_iter().flatten() {
            gaps.insert(format!("no case ran {file}:{}", py_str(lines)));
        }
        let ran_it = count("lines") > 0 || entry.get("cases").is_some();
        if !is_whole && gaps.is_empty() {
            gaps.insert(match ran_it {
                true => "the check could not follow all of its code".into(),
                false => "no case called the function".into(),
            });
        }
        let mut by = fx_obj! {
            // No version: the bytes of the file say what the check found, not which iii made it.
            "tool" => "fx::check",
            "method" => if ran_it { "tested" } else { "read" },
        };
        if is_whole {
            // Each case ended as the file plans, and each line ran: else the grade is lower. A
            // number that the check does not have stays out, and the engine then says `declared`.
            if let Some(cases) = entry.get("cases").and_then(Json::as_i64) {
                by.insert(
                    "cases".into(),
                    fx_obj! { "all" => cases, "passed" => cases }.into(),
                );
            }
            let of_it = handlers.and_then(|of| of.get(id)).into_iter().flatten();
            let lines: usize = of_it.map(|(_, first, last)| last + 1 - first).sum();
            if lines > 0 {
                let lines = lines as i64;
                by.insert(
                    "lines".into(),
                    fx_obj! { "all" => lines, "ran" => lines }.into(),
                );
            }
        }
        // A file whose calls the scan does not know gives no number, and the engine then says
        // `declared`.
        if let Some(calls) = calls_out(plan, id).filter(|_| ran_it) {
            if is_whole {
                let all = calls.len() as i64;
                by.insert(
                    "calls".into(),
                    fx_obj! { "all" => all, "ran" => all }.into(),
                );
            }
            by.extend(assumed(plan, &calls).map(|text| {
                let text = Json::Array(vec![text.into()]);
                ("assumes".to_string(), text)
            }));
        }
        by.insert(
            "gaps".into(),
            Json::Array(gaps.into_iter().map(Json::from).collect()),
        );
        let laws = entry.get("law_tests").and_then(Json::as_obj);
        let kept = laws.into_iter().flatten();
        let kept = kept.filter(|(_, how)| how.as_str() == Some("tested"));
        let kept: Obj = kept.map(|(law, how)| (law.clone(), how.clone())).collect();
        if !kept.is_empty() {
            by.insert("laws".into(), kept.into());
        }
        entry.insert("earned_by".into(), Json::Object(by));
    }
}

/// The functions with a line of [`RunResult::unproved`]: if the list says something of its own code, as for
/// a line that did not run, and the text.
fn unproved_of(runs: &Runs, list: &Obj) -> BTreeMap<String, (bool, String)> {
    let plan = &runs.plan;
    let functions = list.get("functions").and_then(Json::as_obj);
    let has_item = |id: &str| {
        let entry = functions.and_then(|f| f.get(id)).and_then(Json::as_obj);
        entry.is_some_and(|entry| says_something(entry))
    };
    let mut out = BTreeMap::new();
    for (id, parts) in plan.handlers.iter().flatten() {
        let unproved = &runs.of_function(id).unproved;
        let first = parts.iter().find_map(|(file, first, last)| {
            let no_code = plan.no_code.get(file);
            let mut lines = unproved.get(file)?.iter();
            let (line, case) = lines.find(|(line, _)| {
                (*first..=*last).contains(&(**line as usize))
                    && !no_code.is_some_and(|lines| lines.contains(line))
            })?;
            Some(format!(
                "{file}:{line} ran only in the case {case} without its mocks, and that run failed"
            ))
        });
        if let Some(why) = first {
            out.insert(id.clone(), (has_item(id), why));
        }
    }
    out
}

/// What the check knew before the cases, and the functions that the worker registered.
pub(super) fn source_of(plan: &Plan, catalog: &IndexMap<String, Json>) -> String {
    let cases = plan.cases.iter().map(|case| (&case.function, &case.name));
    let cases: Vec<_> = cases.collect();
    let types = (&plan.types, &plan.sites, &plan.observing, &plan.unread);
    let functions = (&plan.handlers, &plan.laws, &plan.throws, &plan.private);
    let files = (&plan.files, &plan.source, &plan.build, &plan.generated);
    let project = &plan.project;
    format!("{cases:?} {types:?} {functions:?} {project:?} {files:?} {catalog:?}")
}

/// What the check saw in one run of `cases.json`.
#[derive(Clone, Debug, Default)]
pub struct OneRun {
    pub plan: Plan,
    pub run: RunResult,
    pub refusals: Refusals,
    /// The functions that the worker called in no function, and that no worker had.
    pub background: BTreeSet<String>,
    /// Each function that a worker of the run registered, with the worker.
    pub owners: IndexMap<String, String>,
    /// The values that its cases took.
    pub hidden: Hidden,
    /// What the calls after the steps say of the laws.
    pub laws: Laws,
}

/// Runs the cases of one run.
pub async fn one_run<D: Driver>(plan: &Plan, driver: &mut D) -> Result<OneRun, RunError> {
    let mut run = run_cases(plan, driver).await?;
    let refusals = driver.refusals();
    // A refused call has its ERROR or its warning.
    run.absent
        .retain(|absent| !refusals.has_call(&plan.name, &absent.call));
    let background = take_background(&mut run.absent);
    let owners = match plan.has_source() {
        true => driver.registered().await?,
        false => IndexMap::new(),
    };
    // The last calls: what they do is in no step.
    let laws = match plan.written {
        // The run before it tried them with the same cases.
        true => Laws::new(),
        false => try_laws(plan, &run, driver).await?,
    };
    Ok(OneRun {
        plan: plan.clone(),
        run,
        refusals,
        background,
        owners,
        hidden: driver.hidden(),
        laws,
    })
}

/// The check of a worker whose `cases.json` has one run.
pub async fn check<D: Driver>(plan: &Plan, driver: &mut D) -> Result<Checked, RunError> {
    let one = one_run(plan, driver).await?;
    conclude(vec![one], driver).await
}

/// The list, the grades and the interface, from what each run saw. `driver` is the one of the last
/// run: it says which functions the engine hosts.
pub async fn conclude<D: Driver>(each: Vec<OneRun>, driver: &mut D) -> Result<Checked, RunError> {
    let runs = Runs::new(each)?;
    let (plan, run) = (&runs.plan, &runs.run);
    let (mut list, mut errors, mut warnings) = build_list(&runs);
    for absent in run.absent.iter().filter(|absent| absent.function == START) {
        if let Some((function_id, case)) = &absent.in_refused {
            let call = runs
                .hidden
                .thing(&Thing::Call(absent.call.function_id.clone()));
            let warning = of_the_start(function_id, case, &call);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
    // For the row of each function that a warning lowers, whatever its grade is without it.
    let mut why_declared = Reasons::new();
    let of_each = runs.all().map(|one| (&one.background, &one.plan.run));
    let in_two_runs = (&runs.background, &plan.run);
    for (background, name) in of_each.chain([in_two_runs]) {
        if background.is_empty() {
            continue;
        }
        let ids = background.iter().map(|id| runs.hidden.id(id));
        let ids: BTreeSet<_> = ids.map(|id| refusals::shown(&id).into_owned()).collect();
        let ids = Vec::from_iter(ids).join(", ");
        let warning = format!(
            "`{}` calls {ids} while the cases run, in no function, and no worker of the run has it: give the run the worker that has it. Each function is at most declared.",
            plan.name,
        );
        add_text(&mut warnings, warning, name);
        refusals::lower(&mut list, &run.mine);
        let why = format!(
            "`{}` calls {ids} in no function, and no worker of the run has it",
            plan.name
        );
        for id in &run.mine {
            let into = why_declared.entry(id.clone()).or_default();
            add_text(into, why.clone(), name);
        }
    }
    // `confirmed` says that a case ran the function.
    let mut reasons: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (id, why) in &run.no_case_ran {
        let why = why.replace("{id}", id);
        reasons.entry(why).or_default().push(id);
    }
    for (why, ids) in reasons {
        warnings.push(format!(
            "`{}`: the engine refused each case of {}: a private function runs only in its own worker, and {why} At most declared.",
            plan.name,
            ids.join(", ")
        ));
    }
    refusals::lower(&mut list, &run.no_case_ran.keys().cloned().collect());
    for id in run.no_case_ran.keys() {
        let why =
            "the engine refused each of its cases: a private function runs only in its own worker";
        why_declared.entry(id.clone()).or_default().push(why.into());
    }
    let has_case = |id: &&String| run.functions.get(*id).is_some_and(|f| f.cases > 0);
    for id in run.shown.keys().filter(|id| !has_case(id)) {
        warnings.push(format!(
            "{id}: {}. At most declared.",
            super::list::NEEDS_CASE
        ));
    }
    let observing = plan.observing.iter().map(|o| o.target.clone()).collect();
    let idle: BTreeSet<String> = idle_of(plan).into_iter().map(String::from).collect();
    for one in runs.all() {
        // What the engine refused in a run counts, whatever the other runs show.
        let (refusals, run, name) = (&one.refusals, &one.run, &one.plan.run);
        let own = Own {
            entry: &one.plan.config_name,
            functions: &run.mine,
        };
        let order: Vec<String> = by_function(&one.plan.cases)
            .into_keys()
            .map(String::from)
            .collect();
        let is_away = |id: &&String| did_not_run(one, id);
        let away: BTreeSet<String> = run.mine.iter().filter(is_away).cloned().collect();
        let cases = refusals::Cases {
            order: &order,
            touched: &run.touched,
            observers: &plan.observing,
            made: run.coverage.is_some().then_some(&run.made),
            observing: &observing,
            not_run: &run.not_run,
            away: &away,
            idle: &idle,
        };
        let mut verdict = refusals::judge(refusals, &plan.name, own, cases);
        refusals::lower(&mut list, &verdict.lowered);
        for (id, texts) in verdict.reasons {
            let into = why_declared.entry(id).or_default();
            for why in texts {
                add_text(into, why, name);
            }
        }
        if run.start.refused {
            verdict.errors.push(Fault::all(refused_text(&plan.name)));
        }
        if refusals.gone {
            verdict.errors.push(Fault::all(format!(
                "`{}` stopped while the check ran: at the end the engine has none of its functions.",
                plan.name
            )));
        }
        for fault in verdict.errors {
            add_fault(&mut errors, fault, name);
        }
        for warning in verdict.warnings {
            add_text(&mut warnings, warning, name);
        }
        // A run that goes two times is one run for the author.
        let same = runs.all().filter(|other| other.plan.run == *name);
        let used = same.flat_map(|other| other.run.loose.used.iter().copied());
        for warning in run.loose.warnings(&one.plan, &used.collect()) {
            add_text(&mut warnings, warning, name);
        }
    }
    let mut laws = Laws::new();
    for one in runs.all() {
        super::laws::add(&mut laws, &one.laws);
        for (id, codes) in &one.run.errors {
            let Some(stated) = plan.throws.get(id) else {
                continue;
            };
            for code in codes.iter().filter(|code| !stated.contains(code)) {
                let text = format!(
                    "{id} ends with the error `{code}`, and its `Throws` does not have it: add it to the type on the registration."
                );
                add_fault(
                    &mut errors,
                    Fault::of(text, std::slice::from_ref(id)),
                    &one.plan.run,
                );
            }
        }
    }
    for (id, tried) in &laws {
        for (law, tried) in tried {
            if let Tried::Broken(how) = tried {
                let text = format!(
                    "{id} is not {law}: {how}. Change the function, or take the law off its registration."
                );
                add_fault(&mut errors, Fault::of(text, std::slice::from_ref(id)), "");
            }
        }
    }
    errors.extend(plan.faults.iter().map(Fault::all));
    for one in runs.all() {
        let source = plan.source.as_ref();
        let not_scanned = source.and_then(|source| not_scanned(plan, source, &one.run));
        if let Some(text) = not_scanned {
            add_fault(&mut errors, Fault::all(text), &one.plan.run);
        }
    }
    warnings.extend(runs.warnings.iter().cloned());
    errors.extend(runs.errors.iter().cloned());
    // The last one: it reads the grades and the ERRORs.
    if runs.written.is_some() {
        unique(&mut errors);
        unique(&mut warnings);
        why_declared.values_mut().for_each(unique);
    }
    warnings.extend(failed_cases(&runs, &errors, &mut list, &mut why_declared));
    laws_of(&mut list, &laws);
    evidence(&mut list, &why_declared, plan);
    warnings.extend(plan.warnings.iter().cloned());
    warnings.extend(renamed(&plan.inferred, &run.mine));
    let mut hosted = if plan.has_source() {
        let called = called(&list, &run.catalog, &plan.files, &runs.owners);
        driver.hosted(&called).await?
    } else {
        BTreeSet::new()
    };
    let (interface, more) = interface_of(plan, &list, &run.catalog, &errors, &hosted, &runs.owners);
    warnings.extend(more);
    // The list of the result has the same facts in `not_seen` and `not_reached`.
    if let Some(Json::Object(functions)) = list.get_mut("functions") {
        for (_, entry) in functions.iter_mut() {
            if let Json::Object(entry) = entry {
                entry.shift_remove("earned_by");
            }
        }
    }
    // The seal warning asks the engine about the refused calls of the run too. An error
    // there loses only that warning. The calls that the engine of the check refused have
    // their ERROR or their warning.
    let own = Own {
        entry: &plan.config_name,
        functions: &run.mine,
    };
    let engine: Vec<EngineCall> = runs
        .all()
        .flat_map(|one| {
            let calls = one.run.engine.iter();
            calls.filter(|call| !one.refusals.has_call(&plan.name, call))
        })
        .cloned()
        .collect();
    let told: BTreeSet<(String, String)> = runs
        .all()
        .flat_map(|one| one.refusals.calls_of(&plan.name))
        .collect();
    let extra: BTreeSet<String> = sealed_calls::refused_functions(&engine, own)
        .difference(&hosted)
        .cloned()
        .collect();
    let mut unanswered = Vec::new();
    for function_id in extra {
        // One at a time: an error loses only its own function.
        match driver.hosted(&BTreeSet::from([function_id.clone()])).await {
            Ok(more) => hosted.extend(more),
            Err(error) => unanswered.push(error.to_string()),
        }
    }
    if !unanswered.is_empty() {
        // The error names the function: "the engine did not describe `F` ...".
        warnings.push(format!(
            "the calls that a seal refuses: {}",
            unanswered.join("; ")
        ));
    }
    warnings.extend(sealed_calls::warnings(
        &interface, &hosted, &engine, own, &told,
    ));
    let mut checked = Checked {
        run: runs.run,
        list,
        errors,
        warnings,
        reasons: why_declared,
        interface,
        boundary: None,
    };
    checked.hide(&runs.hidden);
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::super::observe::EVENTS;
    use super::super::testing::obj;
    use super::*;

    /// The plan keeps the schemas of the target's types, and not the ones of
    /// another worker of the run.
    #[test]
    fn the_plan_has_the_schemas_of_the_target() {
        let schemas = |id: &str| {
            let schemas = Schemas {
                request: Some(iii_fx_scan::Derived::Schema(serde_json::json!({}))),
                response: None,
            };
            BTreeMap::from([(id.to_string(), schemas)])
        };
        let read = |name: &str| Read {
            name: name.into(),
            scan: Scan {
                schemas: schemas(&format!("{name}::f")),
                ..Scan::default()
            },
            ..Read::default()
        };
        let plan = Plan::new(
            "t",
            None,
            vec![],
            &[read("dep"), read("t")],
            &IndexMap::new(),
        );
        assert_eq!(plan.schemas, schemas("t::f"));
    }

    #[test]
    fn an_inferred_id_that_the_run_did_not_register_is_a_warning() {
        let inferred = |line: usize, id: &str| Inferred {
            file: "worker.ts".into(),
            line,
            id: id.into(),
        };
        let mine: BTreeSet<String> = [
            "w::get",
            "w::create2",
            "w::create10",
            "w::created",
            "w::save",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let warnings = renamed(
            &[
                inferred(3, "w::get"),
                inferred(7, "w::create"),
                inferred(9, "w::save"),
                inferred(12, "w::list"),
            ],
            &mine,
        );
        assert_eq!(
            warnings,
            [
                "worker.ts:7: the worker did not register w::create, the id that `fn` infers from the name of the function. It registered w::create10, w::create2. A build tool can rename the function: set `function_id`, or keep the names (`keepNames` in esbuild).",
                "worker.ts:12: the worker did not register w::list, the id that `fn` infers from the name of the function. A build tool can rename the function: set `function_id`, or keep the names (`keepNames` in esbuild).",
            ]
        );
    }

    #[test]
    fn spans_join_the_lines_in_a_row() {
        assert_eq!(spans(&[54, 50, 51, 52]), "50-52,54");
        assert_eq!(spans(&[7]), "7");
        assert_eq!(spans(&[]), "");
    }

    #[test]
    fn a_mock_in_one_line() {
        assert_eq!(
            mock_text(&obj(
                r#"{"type": "http", "host": "carrier.mock", "port": 8080,
                    "request": {"method": "POST", "path": "/v1/shipments"}, "response": {"status": 201}}"#
            )),
            "http carrier.mock:8080 POST /v1/shipments -> 201"
        );
        assert_eq!(
            mock_text(&obj(r#"{"type": "http", "host": "a", "port": 80}"#)),
            "http a:80 any request -> 200"
        );
        assert_eq!(
            mock_text(&obj(
                r#"{"type": "tcp", "host": "c", "port": 6379, "response": {"data": "+PONG\r\n"}}"#
            )),
            "tcp c:6379 -> 7 bytes"
        );
        assert_eq!(
            mock_text(&obj(
                r#"{"type": "tcp", "host": "c", "port": 6379, "response": {"base64": "AAEC"}}"#
            )),
            "tcp c:6379 -> 3 bytes"
        );
        assert_eq!(
            mock_text(&obj(r#"{"type": "tcp", "host": "c", "port": 1}"#)),
            "tcp c:1 -> accepts"
        );
        assert_eq!(
            mock_text(&obj(
                r#"{"type": "function", "function": "a::b", "response": {"error": {}}}"#
            )),
            "function a::b -> error"
        );
        assert_eq!(
            mock_text(&obj(r#"{"type": "file", "path": "/work/x"}"#)),
            "file /work/x"
        );
    }

    /// A run recorded before the test databases loads, and a step with none is written as before.
    #[test]
    fn a_step_with_no_test_database_is_as_before() {
        let step: Step = serde_json::from_str(r#"{"ok": true}"#).expect("an old step");
        assert!(step.databases.is_empty());
        let text = serde_json::to_string(&step).expect("JSON");
        assert!(!text.contains("databases"), "{text}");
        let seen = DbSeen {
            engine: "postgres".into(),
            host: "pg".into(),
            port: 5432,
            database: "shop".into(),
            tables: vec![DbTable {
                access: "delete".into(),
                table: "orders".into(),
                rows: 1,
                no_row: false,
            }],
            statements: 3,
            complete: true,
            unexplained: Vec::new(),
        };
        let step = Step {
            databases: vec![seen],
            ..step
        };
        let text = serde_json::to_string(&step).expect("JSON");
        assert_eq!(serde_json::from_str::<Step>(&text).expect("a step"), step);
        let old: DbSeen = serde_json::from_str("{}").expect("a recorded run");
        assert!(!old.complete);
    }

    #[test]
    fn the_gain_of_the_mocks() {
        let mocks = vec![
            obj(r#"{"type": "http", "host": "a", "port": 80}"#),
            obj(r#"{"type": "file", "path": "/x"}"#),
            obj(r#"{"type": "tcp", "host": "c", "port": 1}"#),
        ];
        let before: RanLines = [("w.ts".to_string(), vec![1, 2])].into();
        let after: RanLines = [
            ("w.ts".to_string(), vec![1, 2, 3, 5]),
            ("x.ts".to_string(), vec![]),
        ]
        .into();
        let (warnings, new) = gain_of(&mocks, &[0], Some(&before), Some(&after));
        assert_eq!(warnings, vec!["the mock tcp c:1 -> accepts was not used"]);
        assert_eq!(new, [("w.ts".to_string(), [3, 5].into())].into());
        let (warnings, new) = gain_of(&mocks, &[0, 2], Some(&before), Some(&before));
        assert_eq!(warnings, vec!["the mocks made no new line run"]);
        assert!(new.is_empty());
        let (warnings, _) = gain_of(&mocks, &[0, 2], None, Some(&after));
        assert!(warnings.is_empty());
    }

    #[test]
    fn the_check_can_run_on_a_spawned_task() {
        fn send<T: Send>(_: &T) {}
        let plan = Plan::default();
        let mut replay = Replay::new(Observed::default());
        send(&check(&plan, &mut replay));
    }

    #[test]
    fn cases_group_by_function_in_the_order_of_the_file() {
        let case = |function: &str, name: &str| Case {
            function: function.into(),
            name: name.into(),
            ..Case::default()
        };
        let cases = vec![case("a::x", "1"), case("b::y", "2"), case("a::x", "3")];
        let grouped = by_function(&cases);
        assert_eq!(
            grouped.keys().copied().collect::<Vec<_>>(),
            vec!["a::x", "b::y"]
        );
        assert_eq!(
            grouped["a::x"]
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["1", "3"]
        );
    }

    /// A driver whose calls ran these lines of `w.ts`, one list per call, and what the check asked
    /// it after the last one.
    struct Lines(Vec<Vec<u32>>, Vec<&'static str>);

    impl Driver for Lines {
        async fn start(&mut self) -> Result<Started, RunError> {
            Ok(Started {
                mine: BTreeSet::from(["w::a".to_string()]),
                step: Step::default(),
            })
        }

        async fn catalog(
            &mut self,
            _: &BTreeSet<String>,
        ) -> Result<IndexMap<String, Json>, RunError> {
            Ok(IndexMap::new())
        }

        async fn call(&mut self, run: Run<'_>) -> Result<Step, RunError> {
            let last = BTreeMap::from([("w.ts".to_string(), self.0.remove(0))]);
            let total = BTreeMap::from([("w.ts".to_string(), FileTotal::default())]);
            Ok(Step {
                ok: true,
                used: if run.with_mocks { vec![0] } else { vec![] },
                snapshot: Some(Snapshot {
                    last,
                    total,
                    ..Snapshot::default()
                }),
                ..Step::default()
            })
        }

        async fn clear_mocks(&mut self) -> Result<(), RunError> {
            Ok(())
        }

        async fn databases_left(&mut self) -> Result<Vec<DbSeen>, RunError> {
            self.1.push("databases");
            Ok(Vec::new())
        }

        async fn refused(&mut self) -> Result<bool, RunError> {
            self.1.push("clients");
            Ok(false)
        }

        fn after_last(&mut self) -> Step {
            self.1.push("calls");
            Step::default()
        }

        async fn hosted(&mut self, _: &BTreeSet<String>) -> Result<BTreeSet<String>, RunError> {
            Ok(BTreeSet::new())
        }

        async fn registered(&mut self) -> Result<IndexMap<String, String>, RunError> {
            Ok(IndexMap::new())
        }
    }

    #[test]
    fn a_function_has_the_lines_and_the_mocks_of_each_group_that_runs_it() {
        let case = |function: &str, host: &str| Case {
            function: function.into(),
            name: host.into(),
            mocks: vec![obj(&format!(
                r#"{{"type": "http", "host": "{host}", "port": 80}}"#
            ))],
            ..Case::default()
        };
        // A direct call, then a call that its observer delivers.
        let plan = Plan {
            name: "w".into(),
            cases: vec![case("w::a", "a"), case("src::emit", "b")],
            observing: vec![Observer {
                file: "w.ts".into(),
                line: 9,
                source: "src::emit".into(),
                target: "w::a".into(),
                args: String::new(),
                functions: vec![],
            }],
            ..Plan::default()
        };
        // The steps without the mocks come after all the others.
        let lines = vec![vec![1, 2], vec![5, 6], vec![1], vec![5]];
        let mut driver = Lines(lines, vec![]);
        let run = futures::executor::block_on(run_cases(&plan, &mut driver)).expect("run");
        // The worker can go on while the databases answer for the last time.
        assert_eq!(driver.1, ["databases", "clients", "calls"]);
        let function = &run.functions["w::a"];
        assert_eq!(function.cases, 2);
        assert_eq!(
            function.lines,
            IndexMap::from([("w.ts".to_string(), "1-2,5-6".to_string())])
        );
        let mocks = function.mocks.as_ref().expect("mocks");
        assert_eq!((mocks.given, mocks.used), (2, 2));
        assert_eq!(
            mocks.new_lines,
            BTreeMap::from([("w.ts".to_string(), BTreeSet::from([2, 6]))])
        );
    }

    /// A worker with a client that keeps its first error. `w::a` and `w::b` need an answer of
    /// `keys:80`, and `w::a` then deletes a file. With the broken client, both do nothing.
    struct Client {
        is_open: Option<bool>,
        steps: Vec<(String, bool)>,
    }

    impl Driver for Client {
        async fn start(&mut self) -> Result<Started, RunError> {
            Lines(vec![], vec![]).start().await
        }

        async fn catalog(
            &mut self,
            _: &BTreeSet<String>,
        ) -> Result<IndexMap<String, Json>, RunError> {
            Ok(IndexMap::new())
        }

        async fn call(&mut self, run: Run<'_>) -> Result<Step, RunError> {
            self.steps.push((run.function.to_string(), run.with_mocks));
            let is_open = *self.is_open.get_or_insert(run.with_mocks);
            let deleted = FileChange {
                access: "delete".into(),
                path: "/work/a".into(),
                detail: "deleted".into(),
            };
            Ok(Step {
                ok: true,
                files: Vec::from_iter((is_open && run.function == "w::a").then_some(deleted)),
                ..Step::default()
            })
        }

        async fn clear_mocks(&mut self) -> Result<(), RunError> {
            Ok(())
        }

        async fn refused(&mut self) -> Result<bool, RunError> {
            Ok(false)
        }

        async fn hosted(&mut self, _: &BTreeSet<String>) -> Result<BTreeSet<String>, RunError> {
            Ok(BTreeSet::new())
        }

        async fn registered(&mut self) -> Result<IndexMap<String, String>, RunError> {
            Ok(IndexMap::new())
        }
    }

    #[test]
    fn a_case_without_its_mocks_hides_no_effect_of_another_case() {
        let mock = obj(r#"{"type": "http", "host": "keys", "port": 80}"#);
        let case = |function: &str, has_mock: bool| Case {
            function: function.into(),
            name: "one".into(),
            mocks: vec![mock.clone(); usize::from(has_mock)],
            ..Case::default()
        };
        let error = |mut case: Case| {
            let answer = Json::Object(obj(r#"{"status": 500}"#));
            case.mocks[0].insert("response".into(), answer);
            case.clean()
        };
        // Also a case whose mock answers with an error: this run has only its step without it.
        let table = [
            (vec![("w::b", true), ("w::a", false)], vec!["w::b"], false),
            (
                vec![("w::b", true), ("w::a", true)],
                vec!["w::b", "w::a"],
                false,
            ),
            (
                vec![("w::b", true), ("w::a", true)],
                vec!["w::b", "w::a"],
                true,
            ),
        ];
        for (mut cases, again, is_error) in table {
            let mut all: Vec<Case> = cases.iter().map(|(id, mock)| case(id, *mock)).collect();
            if is_error {
                all[0] = error(all[0].clone());
                cases.remove(0);
            }
            let plan = Plan {
                name: "w".into(),
                cases: all,
                ..Plan::default()
            };
            let mut driver = Client {
                is_open: None,
                steps: vec![],
            };
            let run = futures::executor::block_on(run_cases(&plan, &mut driver)).expect("run");
            let again = again.into_iter().map(|id| (id, false));
            let steps: Vec<(&str, bool)> = cases.into_iter().chain(again).collect();
            let ran = driver.steps.iter().map(|(id, with)| (id.as_str(), *with));
            assert_eq!(ran.collect::<Vec<_>>(), steps);
            let deleted = Thing::File {
                access: "delete".into(),
                path: "/work/a".into(),
            };
            assert_eq!(run.functions["w::a"].seen.get(&deleted), Some(&vec![]));
        }
    }

    #[test]
    fn a_case_that_is_left_out_changes_no_order() {
        let case = |function: &str, left_out: bool| Case {
            function: function.into(),
            left_out,
            ..Case::default()
        };
        let plan = Plan {
            cases: vec![
                case("w::c", true),
                case("w::b", true),
                case("w::a", false),
                case("w::b", false),
            ],
            ..Plan::default()
        };
        let steps = in_order(&plan).into_iter();
        let steps: Vec<_> = steps.map(|steps| (steps.function, steps.cases)).collect();
        assert_eq!(steps, [("w::b", vec![3]), ("w::a", vec![2])]);
    }

    #[test]
    fn an_error_of_the_build_makes_each_function_unknown() {
        let plan = Plan {
            name: "w".into(),
            faults: vec!["the build reads a.md".into()],
            ..Plan::default()
        };
        let checked =
            futures::executor::block_on(check(&plan, &mut Lines(vec![], vec![]))).expect("check");
        assert_eq!(checked.errors, [Fault::all("the build reads a.md")]);
        assert_eq!(checked.grade_of("w::a", "declared".into()), "unknown");
    }

    /// The case ran `w.ts`, and the scan read no file.
    #[test]
    fn a_file_that_ran_and_was_not_scanned_makes_each_function_unknown() {
        let case = Case {
            function: "w::a".into(),
            ..Case::default()
        };
        let mut plan = Plan {
            name: "w".into(),
            tool: Some(Tool::V8),
            cases: vec![case],
            source: Some(Obj::new()),
            ..Plan::default()
        };
        let checked = |plan: &Plan| {
            let mut driver = Lines(vec![vec![1]], vec![]);
            futures::executor::block_on(check(plan, &mut driver)).expect("check")
        };
        let found = checked(&plan);
        assert_eq!(found.errors.len(), 1);
        assert!(found.errors[0].text.contains("missing: w.ts."));
        assert_eq!(found.grade_of("w::b", "declared".into()), "unknown");
        plan.source = Some(obj(r#"{"w.ts": "sha256:1"}"#));
        assert_eq!(checked(&plan).errors, []);
    }

    /// The start ran a part of `run.es6`, or the coverage does not know its lines, and there is no
    /// case.
    #[test]
    fn a_file_that_only_the_start_ran_is_an_error_with_no_case() {
        let total = |ran, partly| FileTotal {
            lines: 2,
            ran,
            partly,
            ..FileTotal::default()
        };
        for (ran, partly, errors) in [
            (2, vec![(2, "rare()".to_string())], 1),
            (2, vec![], 0),
            (0, vec![], 1),
        ] {
            let snapshot = Snapshot {
                last: [("run.es6".to_string(), vec![1, 2])].into(),
                total: [("run.es6".to_string(), total(ran, partly))].into(),
                ..Snapshot::default()
            };
            let start = Step {
                ok: true,
                snapshot: Some(snapshot),
                ..Step::default()
            };
            let (mut plan, observed) = recorded(&[], start, vec![]);
            plan.cases.clear();
            plan.tool = Some(Tool::V8);
            plan.source = Some(Obj::new());
            let found = futures::executor::block_on(check(&plan, &mut Replay::new(observed)));
            let found = found.expect("check");
            assert_eq!(found.errors.len(), errors);
            assert!(found.run.coverage.is_none());
        }
    }

    /// A replay of one case for each step: `w::a`, `w::b`, `w::c`.
    fn replayed(private: &[&str], steps: Vec<Step>) -> RunResult {
        let (plan, observed) = recorded(private, Step::default(), steps);
        futures::executor::block_on(run_cases(&plan, &mut Replay::new(observed))).expect("run")
    }

    fn recorded(private: &[&str], start: Step, steps: Vec<Step>) -> (Plan, Observed) {
        let ids = ["w::a", "w::b", "w::c"];
        let cases: Vec<Case> = ids
            .iter()
            .map(|&id| Case {
                function: id.into(),
                name: id.into(),
                ..Case::default()
            })
            .collect();
        let observed = Observed {
            start: Started {
                mine: ids.iter().map(|&id| id.to_string()).collect(),
                step: start,
            },
            catalog: ids
                .iter()
                .map(|&id| {
                    let detail = format!("{{\"private\":{}}}", private.contains(&id));
                    (id.to_string(), Json::Object(obj(&detail)))
                })
                .collect(),
            runs: ids
                .iter()
                .zip(steps)
                .map(|(&id, step)| Recorded {
                    function: id.into(),
                    case: id.into(),
                    with_mocks: false,
                    step,
                })
                .collect(),
            ..Observed::default()
        };
        let plan = Plan {
            name: "w".into(),
            cases,
            ..Plan::default()
        };
        (plan, observed)
    }

    fn step(calls: &[(&str, Option<&str>)]) -> Step {
        Step {
            ok: true,
            calls: calls.iter().map(|(id, _)| id.to_string()).collect(),
            called_by: calls
                .iter()
                .filter_map(|(id, by)| {
                    by.map(|by| Delivered {
                        function_id: id.to_string(),
                        caller_function: Some(by.into()),
                    })
                })
                .collect(),
            ..Step::default()
        }
    }

    fn failed(calls: &[(&str, Option<&str>)], refused: bool) -> Step {
        Step {
            ok: false,
            refused,
            ..step(calls)
        }
    }

    /// Who has a call to `state::claim`: `start` and the functions.
    fn claimers(run: &RunResult) -> Vec<String> {
        let has = |seen: &IndexMap<Thing, Vec<usize>>| {
            seen.contains_key(&Thing::Call("state::claim".into()))
        };
        let mut out: Vec<String> = run
            .functions
            .iter()
            .filter(|(_, function)| has(&function.seen))
            .map(|(id, _)| id.clone())
            .collect();
        if has(&run.start.seen) {
            out.push("start".into());
        }
        out.sort();
        out
    }

    const CLAIM: (&str, Option<&str>) = ("state::claim", None);

    #[test]
    fn the_step_of_a_refused_call_goes_to_the_start() {
        for steps in [
            vec![failed(&[CLAIM], true), step(&[]), step(&[])],
            vec![step(&[]), step(&[]), failed(&[CLAIM], true)],
        ] {
            let run = replayed(&["w::a", "w::c"], steps);
            assert_eq!(claimers(&run), ["start"]);
        }
    }

    #[test]
    fn a_failed_call_that_is_not_a_refusal_keeps_its_step() {
        // An error of the worker, also its own `FORBIDDEN`, or a timeout, also of a private
        // function.
        let run = replayed(
            &["w::a"],
            vec![failed(&[CLAIM], false), step(&[]), step(&[])],
        );
        assert_eq!(claimers(&run), ["w::a"]);
        // The list has the function as public.
        let run = replayed(&[], vec![failed(&[CLAIM], true), step(&[]), step(&[])]);
        assert_eq!(claimers(&run), ["w::a"]);
    }

    #[test]
    fn a_call_of_another_handler_is_also_of_its_function() {
        let by_b = ("state::claim", Some("w::b"));
        for steps in [
            vec![step(&[by_b]), step(&[]), step(&[])],
            vec![step(&[]), step(&[]), step(&[by_b])],
            vec![failed(&[by_b], true), step(&[]), step(&[])],
        ] {
            assert!(claimers(&replayed(&["w::a"], steps)).contains(&"w::b".into()));
        }
        // The case keeps the call.
        let run = replayed(&[], vec![step(&[by_b]), step(&[]), step(&[])]);
        assert_eq!(claimers(&run), ["w::a", "w::b"]);
        // A caller that is not a function of the worker moves nothing.
        let other = ("state::claim", Some("x::y"));
        let run = replayed(&[], vec![step(&[other]), step(&[]), step(&[])]);
        assert_eq!(claimers(&run), ["w::a"]);
    }

    /// `w::a` calls `w::c`, which calls `state::claim`. The SDK runs `w::c` in the
    /// process: the record has only the call of `w::c`.
    #[test]
    fn a_call_through_an_own_function_stays_on_the_case() {
        let by_c = ("state::claim", Some("w::c"));
        let run = replayed(&[], vec![step(&[by_c]), step(&[]), step(&[])]);
        assert_eq!(claimers(&run), ["w::a", "w::c"]);
    }

    /// The lines and the calls of a refused step are not the start's lines, and each
    /// call has a warning.
    #[test]
    fn a_refused_step_gives_no_line_to_the_start_and_a_warning() {
        let mut late = failed(&[CLAIM], true);
        late.snapshot = Some(Snapshot {
            last: BTreeMap::from([("w.ts".to_string(), vec![24])]),
            ..Snapshot::default()
        });
        let run = replayed(&["w::a"], vec![late, step(&[]), step(&[])]);
        assert_eq!(run.start.lines, None);
        assert_eq!(
            run.functions["w::a"].lines.get("w.ts").map(String::as_str),
            Some("24")
        );
        assert_eq!(run.refused_warnings.len(), 1);
        assert!(run.refused_warnings[0].contains("state::claim"));
    }

    /// The checked run of `w::a` with a case for each of `ends`, which runs each line of it and of
    /// `w::c`. `None` passes, `Some` is the error. The bool: the run with the mocks of the case.
    fn with_ends(
        ends: &[(bool, Option<&str>)],
        change: impl FnOnce(&mut Plan, &mut Observed),
    ) -> Checked {
        with_private(&[20, 21, 22], |plan, run| {
            let runs = ends.iter().map(|(with_mocks, error)| {
                let mut run = run.runs[0].clone();
                run.with_mocks = *with_mocks;
                run.step.ok = error.is_none();
                run.step.error = error.map(String::from);
                run
            });
            let mocks = ends.iter().any(|(with_mocks, _)| *with_mocks);
            // The step without the mocks comes after all the others.
            let (runs, last): (Vec<_>, Vec<_>) = runs.partition(|run| run.with_mocks == mocks);
            let mut case = plan.cases[0].clone();
            case.mocks
                .extend(mocks.then(|| obj(r#"{"type": "file", "path": "/x"}"#)));
            let cases = vec![case; if mocks { 1 } else { ends.len() }];
            plan.cases.splice(..1, cases);
            run.runs.splice(..1, runs);
            for mut without in last {
                let total = run.runs.last().and_then(|run| run.step.snapshot.clone());
                let snapshot = without.step.snapshot.as_mut().expect("a snapshot");
                snapshot.total = total.expect("a snapshot").total;
                run.runs.push(without);
            }
            change(plan, run);
        })
    }

    /// The warnings on the failed cases of a function.
    fn on_cases(checked: &Checked, id: &str) -> Vec<String> {
        let warnings = checked.warnings.iter();
        let of_it = warnings.filter_map(|w| w.strip_prefix(&format!("{id}: ")));
        let on_cases = of_it.filter(|w| w.contains("the case `") && !w.contains("mock"));
        on_cases.map(String::from).collect()
    }

    const ALL_FAILED: &str = "A case that fails can stop before the function does what it does. Add a case that passes. At most declared.";
    const NO_EFFECT: &str =
        "No effect type and no call says what the function does. At most declared.";
    const NOT_PLANNED: &str = "When the function must fail so, say it in the case: `\"expect\": {\"error\": true}`, or its code in place of `true`. At most declared.";
    const SOME_FAILED: &str = "What it ran counts as run: `confirmed` does not show what the function does after the error.";

    /// A function whose cases all fail did not show what it does, nor did the private function
    /// that it calls. With one that passes, a warning names the one that failed.
    #[test]
    fn a_function_whose_cases_all_fail_is_declared() {
        let late = format!("the case `w::a` ended with {NO_ANSWER}");
        let bad = "the case `w::a` ended with the error `E`";
        let all = |ended: &str| vec![format!("each of its cases failed: {ended}. {ALL_FAILED}")];
        let some = |ended: &str| vec![format!("{ended}. {NOT_PLANNED}")];
        let error = Some("the error `E`");
        let slow = Some(NO_ANSWER);
        let no_value = format!("{NO_VALUE} 1: the case `b` did not pass");
        let none = Some(no_value.as_str());
        let not_called = format!("the case `w::a` ended with {no_value}");
        const NOT_CALLED: &str = "The check did not call the function in this case";
        type Ends<'a> = &'a [(bool, Option<&'a str>)];
        let table: [(Ends, &str, Vec<String>); 10] = [
            (
                &[(false, none)],
                "declared",
                vec![format!(
                    "each of its cases failed: {not_called}. {NOT_CALLED}. Add a case that passes. At most declared."
                )],
            ),
            (
                &[(false, None), (false, none)],
                "confirmed",
                vec![format!(
                    "{not_called}. {NOT_CALLED}: the other ones say what it does."
                )],
            ),
            (&[(false, None)], "confirmed", vec![]),
            (&[(false, error)], "declared", all(bad)),
            (&[(false, error), (false, None)], "declared", some(bad)),
            (&[(false, slow)], "declared", all(&late)),
            (&[(false, None), (false, slow)], "declared", some(&late)),
            // Only the run with the mocks says how the case ends.
            (&[(false, slow), (true, None)], "confirmed", vec![]),
            (&[(false, None), (true, error)], "declared", all(bad)),
            (&[(false, slow), (true, error)], "declared", all(bad)),
        ];
        for (ends, grade, wanted) in table {
            let checked = with_ends(ends, |_, _| {});
            assert_eq!(entry_of(&checked, "w::a").0, grade, "{ends:?}");
            // A case that passed ran all of `w::c`. That another one failed says something of `w::a`.
            let has_passed = grade == "confirmed" || wanted == some(bad) || wanted == some(&late);
            let of_c = if has_passed { "confirmed" } else { "declared" };
            assert_eq!(entry_of(&checked, "w::c").0, of_c, "{ends:?}");
            assert_eq!(on_cases(&checked, "w::a"), wanted, "{ends:?}");
            assert_eq!(checked.error_texts(), [""; 0]);
        }
    }

    /// The file has the evidence, and the rule of the engine gives the same grade for it.
    #[test]
    fn the_evidence_in_the_file_earns_the_grade_of_the_check() {
        let error = Some("the error `E`");
        for ends in [
            &[(false, None)][..],
            &[(false, error)],
            &[(false, None), (false, error)],
        ] {
            let checked = with_ends(ends, |_, _| {});
            let interface = serde_json::to_value(&checked.interface).expect("JSON");
            let functions = interface["functions"].as_array().expect("functions");
            assert!(!functions.is_empty());
            for entry in functions {
                let by = serde_json::from_value(entry["earned_by"].clone()).ok();
                let earned = iii_fx_policy::earned_grade(true, None, by.as_ref());
                let earned = serde_json::to_value(earned).expect("a grade");
                assert_eq!(earned, entry["grade"], "{ends:?} {entry:#}");
            }
        }
    }

    /// Each line ran. A call of other code that a condition on its line can skip makes the function
    /// `declared`, and so does a file whose calls the scan does not know. One that ran is in the
    /// evidence, with what the check assumes of it.
    #[test]
    fn a_call_of_other_code_is_in_the_evidence() {
        use serde_json::json;
        let call = |line: u32, what: &str, can_skip: bool, typed: bool| Outside {
            line,
            column: 1,
            what: what.into(),
            can_skip,
            typed,
        };
        let gap = "w.ts:13: a condition on the line decides if `stripe.charge` runs, and the coverage counts only lines: give the call a line of its own";
        let assumes = json!([
            "other code that it calls does for each input what it did in the cases: `stripe.charge`"
        ]);
        // The one on line 12 is a call of the engine, and the type on `pg` says what it does.
        let calls = |can_skip| {
            vec![
                call(12, "iii.trigger", false, false),
                call(13, "stripe.charge", can_skip, false),
                call(14, "pg", false, true),
            ]
        };
        for (of, grade, gaps, counted, assumes) in [
            (
                Some(calls(false)),
                "confirmed",
                json!([]),
                json!({"all": 3, "ran": 3}),
                assumes.clone(),
            ),
            (
                Some(calls(true)),
                "declared",
                json!([gap]),
                serde_json::Value::Null,
                assumes,
            ),
            (
                Some(vec![]),
                "confirmed",
                json!([]),
                json!({"all": 0, "ran": 0}),
                serde_json::Value::Null,
            ),
        ] {
            let checked = with_ends(&[(false, None)], |plan, _| {
                plan.outside = of.map(|of| ("w.ts".into(), of)).into_iter().collect();
            });
            let interface = serde_json::to_value(&checked.interface).expect("JSON");
            let mut functions = interface["functions"].as_array().expect("functions").iter();
            let entry = functions.find(|entry| entry["id"] == "w::a").expect("w::a");
            let by = &entry["earned_by"];
            assert_eq!(entry["grade"], grade, "{entry:#}");
            assert_eq!(by["gaps"], gaps);
            assert_eq!(by["calls"], counted);
            assert_eq!(by["assumes"], assumes);
        }
    }

    /// A function that makes an observer says which function it observes.
    #[test]
    fn an_observer_that_a_function_makes_is_in_the_interface() {
        let checked = with_ends(&[(false, None)], |plan, _| {
            plan.observing = vec![Observer {
                source: "x::saved".into(),
                target: "w::b".into(),
                file: "w.ts".into(),
                line: 13,
                args: String::new(),
                functions: vec!["w::a".into()],
            }];
        });
        let (grade, items) = entry_of(&checked, "w::a");
        assert_eq!(grade, "confirmed");
        let observes = r#"{"kind": "observe", "function": "x::saved", "evidence": "ran"}"#;
        assert!(items.contains(observes), "{items}");
        assert!(!entry_of(&checked, "w::b").1.contains("observe"));
    }

    /// A case can say that its call ends with an error. Then this end passes, and only this one.
    #[test]
    fn a_case_that_expects_an_error_passes_with_it() {
        let code = |code: &str| Some(Expected::Code(code.into()));
        let any = Some(Expected::Error);
        let error = Some("the error `E`");
        for (expect, end, grade, told) in [
            (any.clone(), error, "confirmed", ""),
            (code("E"), error, "confirmed", ""),
            (
                code("F"),
                error,
                "declared",
                "the error `E`, and `expect` says the error `F`",
            ),
            (
                any.clone(),
                None,
                "declared",
                "a value, and `expect` says an error",
            ),
            (any.clone(), Some(NO_ANSWER), "declared", NO_ANSWER),
            (None, error, "declared", "the error `E`"),
        ] {
            let checked = with_ends(&[(false, None), (false, end)], |plan, _| {
                plan.cases[1].expect = expect.clone();
            });
            let of_it = on_cases(&checked, "w::a");
            assert_eq!(
                entry_of(&checked, "w::a").0,
                grade,
                "{expect:?} {end:?} {of_it:?}"
            );
            assert_eq!(of_it.is_empty(), told.is_empty(), "{of_it:?}");
            assert!(of_it.iter().all(|text| text.contains(told)), "{of_it:?}");
        }
    }

    /// A function that is `declared` for another reason has no warning on a case that fails, but
    /// always one on a case with no answer, with no value for its `take`, or with a message that is
    /// too large.
    #[test]
    fn a_case_with_no_answer_has_a_warning_with_each_grade() {
        let no_value = format!("{NO_VALUE} 1: the case `b` did not pass");
        let warned = |end: &str| vec![format!("the case `w::a` ended with {end}")];
        for (end, wanted) in [
            ("the error `E`", vec![]),
            (NO_ANSWER, warned(NO_ANSWER)),
            (&no_value, warned(&no_value)),
            (TOO_LARGE, warned(TOO_LARGE)),
        ] {
            let checked = with_ends(&[(false, Some(end))], |_, run| {
                for run in &mut run.runs {
                    let total = &mut run.step.snapshot.as_mut().expect("lines").total;
                    let total = total.get_mut("w.ts").expect("w.ts");
                    total.not_run.push((13, String::new()));
                    run.step.snapshot.as_mut().expect("lines").last = Default::default();
                }
            });
            assert_eq!(entry_of(&checked, "w::a").0, "declared");
            assert_eq!(on_cases(&checked, "w::a"), wanted);
        }
    }

    /// The case calls a function of another worker, and `w::a` is the target of an observer of it.
    #[test]
    fn a_failed_case_of_another_worker_is_one_of_the_observer() {
        let (pass, fail) = ((false, None), (false, Some("the error `E`")));
        let slow = (false, Some(NO_ANSWER));
        let of_a = "x::saved";
        for (ends, ids, grade, warnings) in [
            // A case of `x::other` that fails says nothing of `w::a`.
            (vec![pass, fail], [of_a, "x::other"], "confirmed", 0),
            (vec![fail], ["x::other"; 2], "declared", 0),
            (vec![slow], ["x::other"; 2], "declared", 0),
            (vec![pass], [of_a; 2], "confirmed", 0),
            (vec![fail], [of_a; 2], "declared", 1),
            (vec![pass, fail], [of_a; 2], "declared", 1),
            // No observer of `w::a` sees the call of `x::other`.
            (vec![fail, pass], ["w::a", "x::other"], "declared", 1),
            (vec![pass], ["x::other"; 2], "declared", 0),
        ] {
            let checked = with_ends(&ends, |plan, run| {
                for (case, id) in plan.cases[..ends.len()].iter_mut().zip(ids) {
                    case.function = id.into();
                }
                for (run, id) in run.runs[..ends.len()].iter_mut().zip(ids) {
                    run.function = id.into();
                }
                plan.observing = vec![Observer {
                    source: of_a.into(),
                    target: "w::a".into(),
                    file: "w.ts".into(),
                    line: 9,
                    args: String::new(),
                    functions: Vec::new(),
                }];
            });
            assert_eq!(entry_of(&checked, "w::a").0, grade, "{ends:?} {ids:?}");
            assert_eq!(on_cases(&checked, "w::a").len(), warnings, "{ends:?}");
            let of_other = on_cases(&checked, "x::other").len();
            assert_eq!(of_other, usize::from(ends == [slow]), "{ends:?}");
            let text = "w::a: no case calls it or a function that its observer watches.";
            let has_it = checked.warnings.iter().any(|w| w.starts_with(text));
            // The case that failed can have stopped before the write of `w::c`. `w::a` calls that
            // function, so it lists the write: its lines count, and the reason is the case.
            let list = checked.list_text();
            assert!(!list.contains(" ran only in the case "), "{ends:?} {list}");
            let has_none = warnings == 0 && grade == "declared";
            assert_eq!(has_it, has_none, "{ends:?} {:?}", checked.warnings);
        }
    }

    /// `w::c` is private, and the engine sends no event to it: a case of a function of another
    /// worker does not run it.
    #[test]
    fn a_private_target_of_an_observer_did_not_run() {
        let (pass, fail) = ((false, None), (false, Some("the error `E`")));
        for (ends, other, grade) in [
            ([pass, pass], "x::saved", "confirmed"),
            ([fail, pass], "x::saved", "declared"),
            ([fail, pass], "x::other", "declared"),
            ([fail, fail], "x::other", "declared"),
        ] {
            let checked = with_ends(&ends, |plan, run| {
                plan.cases[1].function = other.into();
                run.runs[1].function = other.into();
                run.runs[1].step.snapshot = None;
                plan.observing = vec![Observer {
                    source: "x::saved".into(),
                    target: "w::c".into(),
                    file: "w.ts".into(),
                    line: 9,
                    args: String::new(),
                    functions: Vec::new(),
                }];
            });
            assert_eq!(entry_of(&checked, "w::c").0, grade, "{ends:?} {other}");
            let text = "`w`: the engine refused each case of w::c";
            let has_it = checked.warnings.iter().any(|w| w.starts_with(text));
            assert_eq!(has_it, grade == "declared", "{:?}", checked.warnings);
        }
    }

    /// The run without the mocks fails, and only it runs the line 13.
    #[test]
    fn a_line_that_only_a_failed_run_ran_is_no_proof() {
        const ERROR: Option<&str> = Some("the error `E`");
        type Change = fn(&mut Plan, &mut Observed);
        let table: [(&str, &str, Option<&str>, Change); 8] = [
            // It calls `w::c`: the list says something of its code.
            (
                "nothing else runs it",
                "confirmed",
                Some(SOME_FAILED),
                |_, _| {},
            ),
            // The failure can hide what the line does.
            (
                "nothing else runs it, and it can have an effect",
                "declared",
                None,
                |plan, _| {
                    plan.risks.clear();
                },
            ),
            (
                "and it has no effect",
                "declared",
                Some(NO_EFFECT),
                |plan, _| {
                    plan.sites.clear();
                },
            ),
            ("the run passes", "confirmed", None, |_, run| {
                run.runs[3].step.ok = true;
            }),
            ("another case runs it", "confirmed", None, |_, run| {
                let snapshot = run.runs[1].step.snapshot.as_mut().expect("lines");
                snapshot.last.get_mut("w.ts").expect("w.ts").push(13);
            }),
            (
                "another case runs it and fails",
                "confirmed",
                None,
                |_, run| {
                    let step = &mut run.runs[1].step;
                    step.ok = false;
                    let last = &mut step.snapshot.as_mut().expect("lines").last;
                    last.get_mut("w.ts").expect("w.ts").push(13);
                },
            ),
            ("the start ran it", "confirmed", None, |_, run| {
                let snapshot = run.start.step.snapshot.as_mut().expect("lines");
                snapshot.last.get_mut("w.ts").expect("w.ts").push(13);
            }),
            ("a line with no code", "confirmed", None, |plan, _| {
                plan.no_code = [("w.ts".to_string(), [13].into())].into();
            }),
        ];
        for (name, grade, end, change) in table {
            let checked = with_ends(&[(false, ERROR), (true, None)], |plan, run| {
                let snapshot = run.runs[0].step.snapshot.as_mut().expect("lines");
                let last = snapshot.last.get_mut("w.ts").expect("w.ts");
                last.retain(|line| *line != 13);
                plan.risks = [("w.ts".to_string(), vec![])].into();
                change(plan, run);
            });
            assert_eq!(entry_of(&checked, "w::a").0, grade, "{name}");
            let text = "w::a: w.ts:13 ran only in the case `w::a` without its mocks, and that run failed. ";
            let warnings = checked.warnings.iter();
            let ends: Vec<_> = warnings.filter_map(|w| w.strip_prefix(text)).collect();
            assert_eq!(ends, end.into_iter().collect::<Vec<_>>(), "{name}");
        }
    }

    /// The handler of an event that failed did not show what it does.
    #[test]
    fn a_failed_call_of_an_observer_is_declared() {
        let checked = with_ends(&[(false, None)], |_, run| {
            let why = "a call of its observer failed with `TARGET_ERROR`";
            let of = |id: &str| (id.to_string(), why.to_string());
            // The last one is of the check: the `error` of an observer in `cases.json`.
            run.refusals.events = ["w::a", "x::other", EVENTS].map(of).into();
        });
        assert_eq!(entry_of(&checked, "w::a").0, "declared");
        assert_eq!(entry_of(&checked, "w::c").0, "confirmed");
        let mut warnings = checked.warnings.iter();
        assert!(warnings.any(|w| w.starts_with("w::a: a call of its observer failed")));
        let of_another = |w: &&String| w.contains("x::other") || w.contains(EVENTS);
        assert_eq!(checked.warnings.iter().find(of_another), None);
    }

    /// Each function is `unknown` when the worker stopped, with one ERROR and no more warnings.
    #[test]
    fn a_worker_that_stopped_is_an_error() {
        let ends = [(false, Some("the error `function_not_found`"))];
        let checked = with_ends(&ends, |_, run| run.refusals.gone = true);
        let wanted =
            "`w` stopped while the check ran: at the end the engine has none of its functions.";
        assert_eq!(checked.error_texts(), [wanted]);
        assert_eq!(entry_of(&checked, "w::b").0, "unknown");
        assert_eq!(on_cases(&checked, "w::a"), [""; 0]);
    }

    /// `w::a` (the lines 10-14) and `w::b` (15) are public, and `w::a` calls `w::c`, a private
    /// function (20-22) with the type of a write on 21. The engine refuses the case of `w::c`.
    /// The step of `w::a` ran `ran` too, and the start registered the three.
    fn with_private(ran: &[u32], change: impl FnOnce(&mut Plan, &mut Observed)) -> Checked {
        with_values(Hidden::default(), ran, change)
    }

    /// [`with_private`], and its cases took the values of `hidden`.
    fn with_values(
        hidden: Hidden,
        ran: &[u32],
        change: impl FnOnce(&mut Plan, &mut Observed),
    ) -> Checked {
        // Their first line ran in part at the start.
        let mut all = BTreeSet::new();
        let mut snapshot = |last: &[u32]| {
            all.extend(last.iter().copied());
            let rest = [11, 12, 13, 14, 21, 22, 30].map(|n| (n, String::new()));
            let first = [10, 15, 20].map(|n| (n, String::new()));
            let total = FileTotal {
                not_run: rest.into_iter().filter(|(n, _)| !all.contains(n)).collect(),
                partly: first
                    .into_iter()
                    .filter(|(n, _)| !all.contains(n))
                    .collect(),
                ..FileTotal::default()
            };
            Some(Snapshot {
                last: BTreeMap::from([("w.ts".to_string(), last.to_vec())]),
                total: BTreeMap::from([("w.ts".to_string(), total)]),
                ..Snapshot::default()
            })
        };
        let mut start = snapshot(&[]);
        let first = start.as_mut().and_then(|start| start.last.get_mut("w.ts"));
        first.expect("w.ts").extend([10, 15, 20]);
        let of_a: Vec<u32> = (10..=14).chain(ran.iter().copied()).collect();
        let steps = [step(&[]), step(&[]), failed(&[], true)];
        let steps = steps.into_iter().zip([&of_a[..], &[15], &[]]);
        let steps = steps.map(|(step, last)| Step {
            snapshot: snapshot(last),
            ..step
        });
        let steps = steps.collect();
        let start = Step {
            snapshot: start,
            ..Step::default()
        };
        let (mut plan, mut observed) = recorded(&["w::c"], start, steps);
        plan.tool = Some(Tool::V8);
        let line = |first, last| vec![("w.ts".to_string(), first, last)];
        plan.handlers = Some(BTreeMap::from([
            ("w::a".into(), line(10, 14)),
            ("w::b".into(), line(15, 15)),
            ("w::c".into(), line(20, 22)),
        ]));
        let typed = |line: usize, function: &str, name: &str| Found {
            file: "w.ts".into(),
            line,
            lines: (line, line),
            text: format!("Write<{name}>"),
            effect: Some(obj(&format!(r#"{{"kind": "write", "memory": "{name}"}}"#))),
            why: String::new(),
            functions: vec![function.into()],
        };
        plan.types = vec![typed(15, "w::b", "B"), typed(21, "w::c", "C")];
        plan.sites = vec![Call {
            file: "w.ts".into(),
            line: 12,
            target: Some("w::c".into()),
            how: "fixed text".into(),
            text: "\"w::c\"".into(),
            functions: vec!["w::a".into()],
        }];
        plan.outside = [("w.ts".into(), vec![])].into();
        change(&mut plan, &mut observed);
        let scanned = Scanned {
            name: "w",
            types: &plan.types,
            sites: &plan.sites,
            functions: plan.handlers.as_ref().expect("handlers"),
            unread: &[],
        };
        plan.project = project_of(&[scanned], &IndexMap::new());
        let mut replay = Replay::new(observed);
        replay.hidden = hidden;
        futures::executor::block_on(check(&plan, &mut replay)).expect("run")
    }

    /// The lines `ran` are in the step at `at`, and in full in each total since the start when
    /// `from_start`.
    fn also_ran(run: &mut Observed, at: usize, ran: &[u32], from_start: bool) {
        let step = &mut run.runs[at].step;
        let last = &mut step.snapshot.as_mut().expect("lines").last;
        last.get_mut("w.ts").expect("w.ts").extend(ran);
        let runs = run.runs.iter_mut().map(|run| &mut run.step);
        for step in runs.chain(from_start.then_some(&mut run.start.step)) {
            let total = &mut step.snapshot.as_mut().expect("lines").total;
            let total = total.get_mut("w.ts").expect("w.ts");
            for lines in [&mut total.partly, &mut total.not_run] {
                lines.retain(|(n, _)| !from_start || !(20..=22).contains(n));
            }
        }
    }

    /// The grade and the items of a function in the interface.
    fn entry_of(checked: &Checked, id: &str) -> (String, String) {
        let functions = checked.interface.get("functions").and_then(Json::as_array);
        let mut functions = functions
            .expect("functions")
            .iter()
            .filter_map(Json::as_obj);
        let entry = functions.find(|entry| entry.get("id") == Some(&id.into()));
        let entry = entry.expect("the function");
        (
            py_str(&entry["grade"]),
            super::super::json::dumps(&entry["effects"]),
        )
    }

    /// The reason in the warning on `w::c`, when no case ran it.
    fn no_proof(checked: &Checked) -> Option<&'static str> {
        let text = "refused each case of w::c: ";
        let mut warnings = checked.warnings.iter().filter(|w| w.contains(text));
        let warning = warnings.next()?;
        assert_eq!(warnings.next(), None);
        let mut reasons = [NOT_CALLED, NOT_CLEAR, NOT_TOLD, SHARED, AT_START, NO_RUN].into_iter();
        reasons.find(|why| warning.contains(&why.replace("{id}", "w::c")))
    }

    /// The case that made the worker run its private function is its proof. Its write is in the
    /// chain of the function that calls it, with and without the proof. Its lines are lines of that
    /// function too.
    #[test]
    fn a_private_function_is_proved_by_the_case_of_another() {
        for (ran, grade) in [(&[20, 21, 22][..], "confirmed"), (&[], "declared")] {
            let checked = with_private(ran, |_, _| {});
            assert_eq!(checked.error_texts(), [""; 0]);
            assert_eq!(entry_of(&checked, "w::c").0, grade);
            assert_eq!(no_proof(&checked), ran.is_empty().then_some(NO_RUN));
            let (of_a, items) = entry_of(&checked, "w::a");
            assert_eq!(of_a, grade);
            let from = format!(
                r#""name": "w:C", "place": {{"memory": "C"}}, "from": {{"function": "w::c", "grade": "{grade}"}}"#
            );
            assert!(items.contains(&from), "{items}");
        }
    }

    /// `w::b` writes during the call of it that the case of `w::a` makes, and only the type of
    /// the private `w::c`, which `w::a` calls, explains the write. It stays in the list of `w::a`.
    #[test]
    fn a_private_type_keeps_the_write_of_a_second_call() {
        let checked = with_private(&[20, 21, 22], |plan, run| {
            plan.types.push(Found {
                text: "Write<Notes>".into(),
                effect: Some(obj(r#"{"kind": "write", "folder": "/work/notes"}"#)),
                ..plan.types[1].clone()
            });
            let mut during = step(&[]);
            during.files = vec![FileChange {
                access: "write".into(),
                path: "/work/notes/x".into(),
                detail: "created".into(),
            }];
            run.runs[0].step.second = vec![Second {
                function: "w::b".into(),
                step: during,
                did_not_end: false,
            }];
        });
        assert_eq!(checked.error_texts(), [""; 0]);
        let of_notes: Vec<&str> = checked
            .run
            .functions
            .iter()
            .filter(|(_, of)| of.seen.values().any(|by| by.contains(&2)))
            .map(|(id, _)| id.as_str())
            .collect();
        assert_eq!(of_notes, ["w::a", "w::c"]);
    }

    /// `w::b` writes during the call of it that the case of `w::a` makes, and only the type of
    /// the private `w::c` explains the write. `w::a`, `w::b` or both call `w::c`.
    #[test]
    fn a_private_function_of_the_called_one_explains_a_second_call() {
        for callers in [&["w::a"][..], &["w::b"], &["w::a", "w::b"]] {
            let checked = with_private(&[15, 20, 21, 22], |plan, run| {
                plan.sites[0].functions = callers.iter().map(|c| c.to_string()).collect();
                plan.types.push(Found {
                    text: "Write<Notes>".into(),
                    effect: Some(obj(r#"{"kind": "write", "folder": "/work/notes"}"#)),
                    ..plan.types[1].clone()
                });
                let mut during = step(&[]);
                during.files = vec![FileChange {
                    access: "write".into(),
                    path: "/work/notes/x".into(),
                    detail: "created".into(),
                }];
                run.runs[0].step.second = vec![Second {
                    function: "w::b".into(),
                    step: during,
                    did_not_end: false,
                }];
            });
            assert_eq!(checked.error_texts(), [""; 0], "{callers:?}");
            let functions = checked.run.functions.iter();
            let seen = functions.filter(|(_, of)| of.seen.values().any(|by| by.contains(&2)));
            // A set: the order in which the lists were made says nothing.
            let seen: BTreeSet<&str> = seen.map(|(id, _)| id.as_str()).collect();
            let mut expected: BTreeSet<&str> = callers.iter().copied().collect();
            expected.insert("w::c");
            assert_eq!(seen, expected, "{callers:?}");
        }
    }

    /// The body of an `async fn` with `#[instrument]` has no count: the type on it explains the
    /// write of the case, and the function is `declared`. It explains nothing with a line that has a
    /// count, and it proves no other function.
    #[test]
    fn a_type_on_a_line_with_no_count_can_explain_a_write() {
        let of = |no_count: &[u32], in_private: bool| {
            with_private(&[20, 21, 22], |plan, run| {
                plan.types.push(Found {
                    line: 13,
                    lines: (12, 13),
                    text: "Write<Notes>".into(),
                    effect: Some(obj(r#"{"kind": "write", "folder": "/work/notes"}"#)),
                    functions: vec!["w::a".into()],
                    ..plan.types[0].clone()
                });
                if in_private {
                    let of_a = plan.types.last().expect("a type").clone();
                    plan.types.push(Found {
                        line: 21,
                        lines: (21, 21),
                        functions: vec!["w::c".into()],
                        ..of_a
                    });
                }
                run.runs[0].step.files = vec![FileChange {
                    access: "write".into(),
                    path: "/work/notes/x".into(),
                    detail: "created".into(),
                }];
                let steps = run.runs.iter_mut().map(|run| &mut run.step);
                for step in steps.chain([&mut run.start.step]) {
                    let snapshot = step.snapshot.as_mut().expect("lines");
                    let is_its = |n: &u32| [12, 13].contains(n);
                    let last = snapshot.last.get_mut("w.ts").expect("w.ts");
                    last.retain(|n| !is_its(n));
                    let total = snapshot.total.get_mut("w.ts").expect("w.ts");
                    total.not_run.retain(|(n, _)| !is_its(n));
                    total.not_run.extend([12, 13].map(|n| (n, String::new())));
                    total.no_count = no_count.to_vec();
                }
            })
        };
        let checked = of(&[12, 13], false);
        assert_eq!(checked.error_texts(), [""; 0]);
        let (grade, items) = entry_of(&checked, "w::a");
        assert_eq!(grade, "declared");
        assert!(items.contains(r#""evidence": "seen""#), "{items}");
        assert_eq!(entry_of(&checked, "w::c").0, "declared");
        assert_eq!(no_proof(&checked), Some(NOT_CLEAR));
        // The type of a private function, on a line that ran, is before the one in doubt.
        let checked = of(&[12, 13], true);
        assert_eq!(checked.error_texts(), [""; 0]);
        assert_eq!(entry_of(&checked, "w::a").0, "declared");
        let (_, items) = entry_of(&checked, "w::c");
        assert!(items.contains(r#""evidence": "seen""#), "{items}");
        for no_count in [&[13][..], &[]] {
            let checked = of(no_count, false);
            let wanted = "w::a: write of the file /work/notes/x: seen, no type on a line that ran";
            assert_eq!(checked.error_texts(), [wanted]);
        }
    }

    /// Its start called it too, and a later case registers it again: the proof stays.
    #[test]
    fn a_proof_stays() {
        let checked = with_private(&[20, 21, 22], |_, run| {
            also_ran(run, 0, &[], true);
            also_ran(run, 1, &[20], false);
        });
        assert_eq!(entry_of(&checked, "w::c").0, "confirmed");
        assert_eq!(no_proof(&checked), None);
    }

    /// `w::a` gave no answer and still runs in the case of `w::b`. So `w::b` gets a write of the same type,
    /// or a line of a helper of the two, that `w::a` made.
    #[test]
    fn a_case_beside_a_call_that_can_still_run_confirms_nothing() {
        const SLOW: &str = "a call in the case `slow` of w::a had no answer at the end of the case, so \
                            it could still run in a case that ran this function";
        let slow = || SlowCase {
            function: "w::a".into(),
            case: "slow".into(),
        };
        let check = |write: bool, second: bool, beside: Option<usize>| {
            with_private(&[20, 21, 22], |plan, run| {
                // The case of `w::a` calls `w::b` with `during`.
                if second {
                    also_ran(run, 0, &[15], false);
                    run.runs[0].step.second = vec![Second {
                        function: "w::b".into(),
                        step: step(&[]),
                        did_not_end: false,
                    }];
                }
                if write {
                    plan.types[0].effect = Some(obj(r#"{"kind": "write", "folder": "/work/b"}"#));
                    let of_b = match second {
                        true => &mut run.runs[0].step.second[0].step,
                        false => &mut run.runs[1].step,
                    };
                    of_b.files = vec![FileChange {
                        access: "write".into(),
                        path: "/work/b/x".into(),
                        detail: "created".into(),
                    }];
                } else {
                    let handlers = plan.handlers.as_mut().expect("handlers");
                    let of_b = handlers.get_mut("w::b").expect("w::b");
                    of_b.push(("w.ts".into(), 30, 30));
                    also_ran(run, 1, &[30], false);
                    for run in &mut run.runs[1..] {
                        let total = &mut run.step.snapshot.as_mut().expect("lines").total;
                        let total = total.get_mut("w.ts").expect("w.ts");
                        total.not_run.retain(|(n, _)| *n != 30);
                    }
                }
                if let Some(at) = beside {
                    run.runs[at].step.beside = Some(slow());
                }
            })
        };
        for write in [true, false] {
            for (second, beside, low) in [
                (false, None, &[][..]),
                (false, Some(1), &["w::b"]),
                // Also the private function that the case ran.
                (false, Some(0), &["w::a", "w::c"]),
                (true, None, &[]),
                // Also the function that the case calls with `during`.
                (true, Some(0), &["w::a", "w::b", "w::c"]),
            ] {
                let checked = check(write, second, beside);
                assert_eq!(checked.error_texts(), [""; 0]);
                for id in ["w::a", "w::b", "w::c"] {
                    let is_low = low.contains(&id);
                    let grade = if is_low { "declared" } else { "confirmed" };
                    let form = format!("{id} {write} {second} {beside:?}");
                    assert_eq!(entry_of(&checked, id).0, grade, "{form}");
                    let of_id = |w: &&String| w.starts_with(&format!("{id}: "));
                    let mut warnings = checked.warnings.iter().filter(of_id);
                    assert_eq!(warnings.any(|w| w.contains(SLOW)), is_low, "{form}");
                }
            }
        }
    }

    /// `w::c` is private. `w::a` gave no answer and can still run in the second step.
    #[test]
    fn a_private_function_in_a_step_beside_a_slow_call_is_declared() {
        const ALL: &[u32] = &[20, 21, 22];
        let mut wrong = Vec::new();
        for (name, callers, function, in_first, in_second, [alone, beside]) in [
            (
                "the later case calls it too",
                &["w::a", "w::b"][..],
                "w::b",
                ALL,
                ALL,
                ["confirmed", "declared"],
            ),
            (
                "only the later case ran it",
                &["w::a", "w::b"],
                "w::b",
                &[][..],
                ALL,
                ["confirmed", "declared"],
            ),
            // The slow call ran it there.
            (
                "only the slow case calls it",
                &["w::a"],
                "w::b",
                &[],
                ALL,
                ["declared", "declared"],
            ),
            (
                "it did not run there",
                &["w::a", "w::b"],
                "w::b",
                ALL,
                &[],
                ["confirmed", "confirmed"],
            ),
            (
                "the target of an observer calls it",
                &["w::b"],
                "x::saved",
                &[],
                ALL,
                ["confirmed", "declared"],
            ),
        ] {
            for (is_beside, grade) in [(false, alone), (true, beside)] {
                let checked = with_private(in_first, |plan, run| {
                    plan.sites[0].functions = callers.iter().map(|id| id.to_string()).collect();
                    plan.cases[1].function = function.into();
                    run.runs[1].function = function.into();
                    also_ran(run, 1, in_second, in_second == ALL);
                    if function == "x::saved" {
                        plan.observing = vec![Observer {
                            source: function.into(),
                            target: "w::b".into(),
                            file: "w.ts".into(),
                            line: 9,
                            args: String::new(),
                            functions: Vec::new(),
                        }];
                    }
                    run.runs[1].step.beside = is_beside.then(|| SlowCase {
                        function: "w::a".into(),
                        case: "slow".into(),
                    });
                });
                let of_c = |w: &&String| w.starts_with("w::c: ") && w.contains("`slow` of w::a");
                let has_it = checked.warnings.iter().any(|w| of_c(&w));
                let got = entry_of(&checked, "w::c").0;
                if got != grade || has_it != (is_beside && alone != beside) {
                    wrong.push((name, is_beside, got, has_it));
                }
            }
        }
        assert_eq!(wrong, []);
    }

    /// `RegisterFunction::new(|event| Ok(event))`: its line ran in part at the start.
    #[test]
    fn a_handler_of_one_line_is_proved() {
        let checked = with_private(&[20], |plan, _| {
            let handlers = plan.handlers.as_mut().expect("handlers");
            handlers.insert("w::c".into(), vec![("w.ts".into(), 20, 20)]);
        });
        assert_eq!(no_proof(&checked), None);
    }

    /// No proof: the function is `declared`, as with no run.
    #[test]
    fn a_run_that_can_be_of_another_is_no_proof() {
        type Change = fn(&mut Plan, &mut Observed);
        const ALL: &[u32] = &[20, 21, 22];
        fn parts(plan: &mut Plan, parts: &[(usize, usize)]) {
            let parts = parts.iter().map(|&(a, b)| ("w.ts".into(), a, b)).collect();
            let handlers = plan.handlers.as_mut().expect("handlers");
            handlers.insert("w::c".into(), parts);
        }
        let cases: [(&str, &str, &[u32], Change); 15] = [
            ("its handler is also of `w::d`", SHARED, ALL, |plan, _| {
                let handlers = plan.handlers.as_mut().expect("handlers");
                handlers.insert("w::d".into(), handlers["w::c"].clone());
            }),
            (
                "the case registers it again: 20 ran in part",
                NO_RUN,
                &[],
                |plan, run| {
                    parts(plan, &[(20, 20)]);
                    also_ran(run, 0, &[20], false);
                },
            ),
            (
                "and 20 ran in full at the start",
                AT_START,
                &[],
                |plan, run| {
                    parts(plan, &[(20, 20)]);
                    also_ran(run, 0, &[20], true);
                },
            ),
            // `})`, which is no line of the totals.
            ("and 23 is its last line", NO_RUN, &[], |plan, run| {
                parts(plan, &[(20, 23)]);
                also_ran(run, 0, &[20, 23], true);
            }),
            (
                "and a loop runs its helper, not its handler on 20",
                NO_RUN,
                &[30],
                |plan, run| {
                    parts(plan, &[(20, 20), (30, 30)]);
                    also_ran(run, 0, &[20], false);
                },
            ),
            (
                "a loop runs it in the case of `w::b`, which does not call it",
                NOT_CALLED,
                &[],
                |_, run| {
                    also_ran(run, 0, &[], true);
                    also_ran(run, 1, ALL, true);
                },
            ),
            (
                "a loop runs it, also while the engine refuses its case",
                NOT_CALLED,
                ALL,
                |_, run| {
                    also_ran(run, 2, &[21], true);
                },
            ),
            (
                "a loop runs it, while the engine refuses a case that calls it",
                NOT_CALLED,
                &[],
                |plan, run| {
                    plan.sites[0].functions.push("w::c".into());
                    also_ran(run, 2, ALL, true);
                },
            ),
            (
                "it ran again after the answer of `w::a`",
                NOT_CALLED,
                ALL,
                |_, run| {
                    also_ran(run, 1, ALL, true);
                },
            ),
            (
                "20 and 21 ran in full at the start",
                AT_START,
                &[],
                |plan, run| {
                    parts(plan, &[(20, 21)]);
                    also_ran(run, 0, &[20, 21], true);
                },
            ),
            ("the case that calls it fails", NO_RUN, ALL, |_, run| {
                run.runs[0].step.ok = false;
            }),
            ("a write with no type", NOT_CLEAR, ALL, |_, run| {
                run.runs[0].step.files = vec![FileChange {
                    access: "write".into(),
                    path: "/work/x".into(),
                    detail: "created".into(),
                }];
            }),
            (
                "a statement that the database does not explain",
                NOT_CLEAR,
                ALL,
                |_, run| {
                    run.runs[0].step.databases = vec![DbSeen {
                        engine: "postgres".into(),
                        host: "db".into(),
                        port: 5432,
                        database: "shop".into(),
                        tables: Vec::new(),
                        statements: 1,
                        complete: false,
                        unexplained: vec!["DROP INDEX".into()],
                    }];
                },
            ),
            ("a call with no caller", NOT_CLEAR, ALL, |plan, run| {
                run.runs[0].step.calls = vec!["x::y".into()];
                // The next step, of another caller, says nothing of the first.
                plan.sites[0].functions.push("w::b".into());
                also_ran(run, 1, ALL, true);
            }),
            (
                "a call to nobody with no caller",
                NOT_CLEAR,
                ALL,
                |_, run| {
                    run.runs[0].step.engine = vec![EngineCall {
                        function_id: "x::y".into(),
                        nobody: true,
                        ..EngineCall::default()
                    }];
                },
            ),
        ];
        let wrong = cases.into_iter().filter(|(_, why, ran, change)| {
            let checked = with_private(ran, *change);
            (entry_of(&checked, "w::c").0.as_str(), no_proof(&checked)) != ("declared", Some(*why))
        });
        let wrong: Vec<&str> = wrong.map(|(name, ..)| name).collect();
        assert_eq!(wrong, [""; 0]);
    }

    #[test]
    fn a_name_that_is_only_asked_needs_a_type_as_a_connection() {
        let checked = with_values(Hidden::default(), &[20, 21, 22], |_, run| {
            run.runs[0].step.dns_only = vec!["data.evil.example".into()];
        });
        let errors = checked.error_texts();
        let text = "w::a: dns data.evil.example: seen, no type on a line that ran";
        assert!(
            errors.iter().any(|error| error.starts_with(text)),
            "{errors:#?}"
        );
    }

    /// The check of `w::a` with the type of a connection to `db.internal` on `line`, after its
    /// step asked for that name.
    fn asked_with_a_type_on(line: usize) -> Checked {
        with_private(&[20, 21, 22], |plan, run| {
            let at_host = r#"{"kind": "connect", "host": "db.internal", "port": 1}"#;
            let of_a = line < 20;
            plan.types.push(Found {
                line,
                lines: (line, line),
                text: "Connect<Db>".into(),
                effect: Some(obj(at_host)),
                functions: vec![if of_a { "w::a" } else { "w::c" }.into()],
                ..plan.types[0].clone()
            });
            run.runs[0].step.dns_only = vec!["db.internal".into()];
        })
    }

    #[test]
    fn a_type_of_a_private_function_explains_a_name() {
        let checked = asked_with_a_type_on(21);
        let errors = checked.error_texts();
        assert!(
            !errors.iter().any(|error| error.contains("dns db.internal")),
            "{errors:#?}"
        );
    }

    #[test]
    fn a_name_is_no_evidence_for_its_type() {
        let checked = asked_with_a_type_on(12);
        let effects = entry_of(&checked, "w::a").1;
        assert!(
            effects.contains(r#""name": "w:Db""#) && effects.contains(r#""evidence": "ran""#),
            "{effects}"
        );
        assert!(!effects.contains(r#""seen""#), "{effects}");
    }

    /// Two checks with another value in each name that the worker makes give the same result, and
    /// no part of it has the value. A type that says the text in its place explains nothing.
    #[test]
    fn a_value_of_a_case_is_in_no_result() {
        let check = |id: &str, short: &str| {
            let mut hidden = Hidden::default();
            hidden.take("begin", "/id", &serde_json::json!(id));
            hidden.take("begin", "/n", &serde_json::json!(short));
            let checked = with_values(hidden, &[20, 21, 22], |plan, run| {
                let typed = |line, effect: &str| Found {
                    line,
                    lines: (line, line),
                    text: format!("Write<T{line}>"),
                    effect: Some(obj(effect)),
                    functions: vec!["w::a".into()],
                    ..plan.types[0].clone()
                };
                let types = [
                    typed(12, r#"{"kind": "write", "folder": "/work/data"}"#),
                    typed(
                        13,
                        r#"{"kind": "write", "file": "/work/<take begin /id>.f"}"#,
                    ),
                ];
                plan.types.extend(types);
                let paths = [
                    format!("/work/data/{id}.json"),
                    format!("/work/{id}.f"),
                    format!("/work/{short}.f"),
                    "/work/m.f".to_string(),
                ];
                let step = &mut run.runs[0].step;
                step.files = Vec::from(paths.map(|path| FileChange {
                    access: "write".into(),
                    path,
                    detail: "created".into(),
                }));
                step.files.sort_by(|a, b| a.path.cmp(&b.path));
                step.found = vec![Flow {
                    protocol: "tcp".into(),
                    host: format!("{}.example.invalid", id.to_lowercase()),
                    port: 80,
                    action: "allowed".into(),
                    count: 1,
                }];
                step.calls = vec![format!("x::{id}")];
                step.not_own = step.calls.clone();
                step.called_by = vec![Delivered {
                    function_id: format!("x::{id}"),
                    caller_function: Some("w::a".into()),
                }];
                let engine = |function_id: String, nobody| EngineCall {
                    function_id,
                    caller_function: Some("w::a".into()),
                    id: Some(id.into()),
                    nobody,
                    ..EngineCall::default()
                };
                step.engine = vec![
                    engine(format!("y::{id}"), true),
                    engine("configuration::get".into(), false),
                ];
                // What a refused step has is of the start.
                run.runs[2].step.files = vec![FileChange {
                    access: "write".into(),
                    path: format!("/work/{id}.start"),
                    detail: "created".into(),
                }];
                run.refusals.add(refusals::Refused {
                    action: refusals::RefusedAction::Call,
                    worker: Some("w".into()),
                    namespace: String::new(),
                    function_id: Some(format!("compose::{id}")),
                    caller_function_id: Some("w::a".into()),
                    id: None,
                    during: Some("w::a".into()),
                });
            });
            let errors = checked.error_texts();
            let files = ["<take begin /id>.f", "<take begin /n>.f", "m.f"];
            for file in files {
                let text = format!("w::a: write of the file /work/{file}: seen, no type on a line");
                let of_it = errors.iter().filter(|error| error.starts_with(&text));
                assert_eq!(of_it.count(), 1, "{file}: {errors:#?}");
            }
            let all = format!(
                "{}\n{}\n{errors:#?}\n{:#?}\n{:#?}",
                serde_json::to_string(&checked.interface).expect("JSON"),
                serde_json::to_string(&checked.list).expect("JSON"),
                checked.warnings,
                checked.reasons
            );
            for value in [id, &id.to_lowercase(), &format!("{short}.f")] {
                assert!(!all.contains(value), "{value}: {all}");
            }
            assert!(all.contains("compose::<take begin /id>"), "{all}");
            let effects = entry_of(&checked, "w::a").1;
            assert!(effects.contains(r#""an id not known""#), "{effects}");
            assert!(!effects.contains("x::"), "{effects}");
            all
        };
        // One is before `m.f`, and one is after it.
        let [one, two] = [("0A7f-90210-77", "3"), ("zB7f-11746-21", "r")].map(|(a, b)| check(a, b));
        assert_eq!(one, two);
    }

    /// A worker can use a text of a payload as the name of a function, and a case can give it a
    /// large one. No result has it, and the call has an id that is not known.
    #[test]
    fn a_large_name_is_cut_in_each_result() {
        let large = |last: &str| format!("{}{last}", "é".repeat(500_000));
        let nobody = |last: &str, caller: Option<&str>| EngineCall {
            function_id: large(last),
            caller_function: caller.map(String::from),
            nobody: true,
            ..EngineCall::default()
        };
        let engine = |function_id: &str, caller: Option<&str>| EngineCall {
            function_id: function_id.into(),
            namespace: large("n"),
            caller_function: caller.map(String::from),
            id: Some(large("i")),
            about: Some(large("f")),
            about_namespace: Some(large("n")),
            nobody: false,
            no_error: false,
        };
        let own = Some("w::a");
        let calls = |caller| {
            vec![
                nobody("x", caller),
                nobody("y", caller),
                engine("configuration::get", caller),
                engine("engine::observers::list", caller),
                engine("engine::functions::info", caller),
            ]
        };
        for (at, caller) in [(0, own), (0, None), (2, own), (2, None)] {
            let checked = with_private(&[20, 21, 22], |_, run| {
                run.runs[at].step.engine = calls(caller);
                run.runs[at].step.calls.push(large("z"));
            });
            let interface = serde_json::to_string(&checked.interface).expect("JSON");
            let list = serde_json::to_string(&checked.list).expect("JSON");
            let texts = [interface, list, checked.warnings.join("\n")];
            let texts = texts.into_iter().chain(checked.error_texts());
            let reasons = checked.reasons.values().flatten().cloned();
            for text in texts.chain(reasons) {
                let start = text.find("ééé").unwrap_or(0);
                let shown: String = text
                    .chars()
                    .skip(start.saturating_sub(200))
                    .take(400)
                    .collect();
                assert!(text.len() < 50_000, "{at} {caller:?}: {shown}");
            }
            // The engine cannot read such an id: an effect set takes the function as `unknown`.
            let effects = entry_of(&checked, "w::a").1;
            let unknown = effects.contains(r#""kind": "unknown""#);
            assert_eq!(
                unknown,
                caller.is_some() || at == 0,
                "{at} {caller:?}: {effects}"
            );
        }
    }

    /// A worker in each language: `w::a` calls `w::b`, a private function registered by its name,
    /// and `w::c`, one with its handler in the registration. Before each line: `s` it ran at the
    /// start, `p` it ran in part then, `r` only the case of `w::a` runs it.
    const PRIVATE: [(&str, &str, Tool); 4] = [
        (
            "index.ts",
            "\
s|import { registerWorker } from 'iii-sdk'
s|const iii = registerWorker(process.env.III_URL!)
r|async function named(payload: object) {
r|  return { total: Object.keys(payload).length }
r|}
p|iii.registerFunction('w::a', async (payload: object) => {
r|  await iii.trigger({ function_id: 'w::b', payload })
r|  return await iii.trigger({ function_id: 'w::c', payload })
p|})
s|iii.registerFunction('w::b', named, { private: true })
p|iii.registerFunction('w::c', async (payload: object) => {
r|  return { total: Object.keys(payload).length }
p|}, { private: true })
",
            Tool::V8,
        ),
        (
            "main.py",
            "\
s|from iii import fn, register_worker
s|worker = register_worker()
s|def named(payload):
r|    return {'total': len(payload)}
s|def a(payload):
r|    worker.trigger({'function_id': 'w::b', 'payload': payload})
r|    return worker.trigger({'function_id': 'w::c', 'payload': payload})
s|worker.register_function('w::a', a)
s|worker.register_function(
s|    'w::b',
s|    named,
s|    private=True,
s|)
s|@fn(private=True)
s|def c(payload):
r|    return {'total': len(payload)}
",
            Tool::CoveragePy,
        ),
        (
            "src/main.rs",
            "\
r|async fn named(input: Value) -> Result<Value, Error> {
r|    Ok(json!({ \"total\": input }))
r|}
s|#[tokio::main]
s|async fn main() {
s|    let iii = register_worker(\"ws://127.0.0.1:49134\", InitOptions::default());
p|    iii.register_function(\"w::a\", RegisterFunction::new_async(|input: Value| async move {
r|        iii.call(CallRequest::new(\"w::b\", input.clone())).await?;
r|        iii.call(CallRequest::new(\"w::c\", input)).await
p|    }));
s|    iii.register_function(\"w::b\", RegisterFunction::new_async(named).private());
s|    iii.register_function(
s|        \"w::c\",
p|        RegisterFunction::new_async(|input: Value| async move {
r|            Ok::<Value, Error>(json!({ \"total\": input }))
p|        })
s|        .private(),
s|    );
s|}
",
            Tool::Llvm,
        ),
        (
            "main.go",
            "\
s|package main
r|func named(ctx context.Context, data json.RawMessage) (any, error) {
r|	return map[string]any{\"total\": len(data)}, nil
r|}
r|func a(ctx context.Context, data json.RawMessage) (any, error) {
r|	client.Trigger(ctx, iii.TriggerRequest{FunctionID: \"w::b\", Payload: data})
r|	return client.Trigger(ctx, iii.TriggerRequest{FunctionID: \"w::c\", Payload: data})
r|}
s|func main() {
s|	client = iii.RegisterWorker(\"\")
s|	client.RegisterFunction(\"w::a\", a)
s|	client.RegisterFunction(\"w::b\", named, iii.RegisterFunctionOptions{Private: true})
p|	client.RegisterFunction(\"w::c\", func(ctx context.Context, data json.RawMessage) (any, error) {
r|		return map[string]any{\"total\": len(data)}, nil
p|	}, iii.RegisterFunctionOptions{Private: true})
s|}
",
            Tool::GoCover,
        ),
    ];

    /// The check of one of [`PRIVATE`]. `change` gets the step of `w::a` and its lines.
    /// The private ones have a case, which the engine refuses, with `own_cases`.
    fn with_language(
        at: usize,
        own_cases: bool,
        change: impl FnOnce(&mut Plan, &mut Step, &mut Vec<u32>),
    ) -> Checked {
        with_code(at, None, own_cases, change)
    }

    /// The same. `more`: a line, and code that comes first on it.
    fn with_code(
        at: usize,
        more: Option<(usize, &str)>,
        own_cases: bool,
        change: impl FnOnce(&mut Plan, &mut Step, &mut Vec<u32>),
    ) -> Checked {
        let (file, text, tool) = PRIVATE[at];
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path().join(file);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("the folder");
        let mut code: Vec<String> = text.lines().map(|line| line[2..].to_string()).collect();
        if let Some((line, first)) = more {
            let line = &mut code[line - 1];
            let start = line.len() - line.trim_start().len();
            line.insert_str(start, first);
        }
        std::fs::write(&path, code.join("\n")).expect("the source");
        let scan = iii_fx_scan::scan_worker(folder.path(), None, Some("w")).expect("the scan");
        let of = |kinds: &str| -> Vec<u32> {
            let lines = (1..).zip(text.lines());
            let of_kind = lines.filter(|(_, line)| kinds.contains(&line[..1]));
            of_kind.map(|(n, _)| n).collect()
        };
        // The lines of a step, and the ones that no case ran until its end.
        let snapshot = |last: Vec<u32>, ran: &[u32]| {
            let left = |kind| {
                let left = of(kind).into_iter().filter(|n| !ran.contains(n));
                left.map(|n| (n, String::new())).collect()
            };
            let total = FileTotal {
                not_run: left("r"),
                partly: left("p"),
                ..FileTotal::default()
            };
            Some(Snapshot {
                last: BTreeMap::from([(file.to_string(), last)]),
                total: BTreeMap::from([(file.to_string(), total)]),
                ..Snapshot::default()
            })
        };
        let start = Step {
            snapshot: snapshot(of("sp"), &[]),
            ..Step::default()
        };
        let read = Read {
            name: "w".into(),
            no_code: no_code_lines(folder.path(), &scan.functions),
            scan,
            ..Read::default()
        };
        let mut plan = Plan::new("w", Some(tool), Vec::new(), &[read], &IndexMap::new());
        let (mut of_a, mut ran) = (step(&[]), of("rp"));
        change(&mut plan, &mut of_a, &mut ran);
        of_a.snapshot = snapshot(ran.clone(), &ran);
        let refused = Step {
            snapshot: snapshot(Vec::new(), &ran),
            ..failed(&[], true)
        };
        let steps = vec![of_a, refused.clone(), refused];
        let (recorded, mut observed) = recorded(&["w::b", "w::c"], start, steps);
        plan.cases = recorded.cases;
        if !own_cases {
            plan.cases.truncate(1);
            observed.runs.truncate(1);
        }
        futures::executor::block_on(check(&plan, &mut Replay::new(observed))).expect("run")
    }

    /// Private functions with no effect: the case of `w::a` calls them, ran each line of them, and saw
    /// nothing. Their lines are lines of `w::a` too.
    #[test]
    fn the_case_of_its_caller_shows_a_private_function_with_no_effect() {
        let write = || FileChange {
            access: "write".into(),
            path: "/work/x".into(),
            detail: "created".into(),
        };
        // The line on which `w::a` calls `w::b`.
        let of_a: [usize; 4] = [7, 6, 8, 6];
        let direct = [
            "await named(payload); ",
            "named(payload); ",
            "named(input.clone()).await?; ",
            "named(ctx, data); ",
        ];
        let mut wrong = Vec::new();
        for (at, (file, ..)) in PRIVATE.iter().enumerate() {
            let mut are = |what: &str, checked: &Checked, wanted: [&str; 3]| {
                let grades = ["w::a", "w::b", "w::c"].map(|id| entry_of(checked, id).0);
                if grades != wanted {
                    let more = (checked.error_texts(), &checked.warnings);
                    wrong.push(format!(
                        "{file}, {what}: {grades:?} {more:#?} {}",
                        checked.list_text()
                    ));
                }
            };
            let checked = with_language(at, true, |_, _, _| {});
            assert_eq!(checked.error_texts(), [""; 0], "{file}");
            are("each line ran", &checked, ["confirmed"; 3]);
            let needs = |w: &&String| w.contains("needs a case of its own");
            assert_eq!(checked.warnings.iter().find(needs), None, "{file}");

            // `confirmed` needs a case of the function.
            let checked = with_language(at, false, |_, _, _| {});
            assert_eq!(checked.error_texts(), [""; 0], "{file}");
            are(
                "no own case",
                &checked,
                ["confirmed", "declared", "declared"],
            );

            let of = |id: &str| format!("{id}: a private function needs a case of its own too, ");
            for id in ["w::b", "w::c"] {
                let has_it = checked.warnings.iter().any(|w| w.starts_with(&of(id)));
                assert!(has_it, "{file}: {id}");
            }

            // `w::a` calls the handler of `w::b` in the code too: its run says nothing of `w::b`.
            let checked = with_code(at, Some((of_a[at], direct[at])), true, |_, _, _| {});
            are(
                "one more caller",
                &checked,
                ["confirmed", "unknown", "confirmed"],
            );

            // The case fails: no proof of the two.
            let checked = with_language(at, true, |_, step, _| step.ok = false);
            assert_eq!(checked.error_texts(), [""; 0], "{file}");
            are("the case fails", &checked, ["declared"; 3]);

            // A write that the type of `w::a` explains can be of the other two too: a wrapper at the
            // registration, or a value of a library that starts when somebody waits for it. What the
            // check saw goes before what their code says.
            let checked = with_language(at, true, |plan, step, _| {
                step.files = vec![write()];
                plan.types.push(Found {
                    file: file.to_string(),
                    line: of_a[at],
                    lines: (of_a[at], of_a[at]),
                    text: "Write<Work>".into(),
                    effect: Some(obj(r#"{"kind": "write", "folder": "/work/"}"#)),
                    why: String::new(),
                    functions: vec!["w::a".into()],
                });
            });
            assert_eq!(checked.error_texts(), [""; 0], "{file}");
            are(
                "a write of w::a",
                &checked,
                ["confirmed", "declared", "declared"],
            );

            // A write that no type states can be of each of them.
            let checked = with_language(at, true, |_, step, _| step.files = vec![write()]);
            are("a write", &checked, ["unknown"; 3]);

            // The case does not reach them, and these lines are of `w::a` too: the check cannot read
            // what a line does that did not run, in a worker with no type.
            for own_cases in [true, false] {
                let checked = with_language(at, own_cases, |plan, _, ran| {
                    let of_a = &plan.handlers.as_ref().expect("handlers")["w::a"];
                    let is_in = |n: usize| of_a.iter().any(|(_, a, b)| (*a..=*b).contains(&n));
                    ran.retain(|&n| is_in(n as usize));
                });
                are("not reached", &checked, ["unknown"; 3]);
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }

    /// `w::b` calls `w::c`, and an observer of `x::saved` calls `w::b`. Only its event can run them.
    #[test]
    fn the_caller_of_a_private_function_is_of_the_source_of_the_case() {
        let mut wrong = Vec::new();
        for (source, grade, why) in [
            ("x::saved", "confirmed", None),
            ("x::other", "declared", Some(NOT_CALLED)),
            ("x::none", "declared", Some(NOT_CALLED)),
        ] {
            let checked = with_private(&[20, 21, 22], |plan, run| {
                plan.sites[0].functions = vec!["w::b".into()];
                plan.cases[0].function = source.into();
                run.runs[0].function = source.into();
                let to = |source: &str, target: &str| Observer {
                    source: source.into(),
                    target: target.into(),
                    file: "w.ts".into(),
                    line: 9,
                    args: String::new(),
                    functions: Vec::new(),
                };
                plan.observing = vec![to("x::saved", "w::b"), to("x::other", "w::a")];
            });
            if (entry_of(&checked, "w::c").0.as_str(), no_proof(&checked)) != (grade, why) {
                wrong.push(source);
            }
        }
        assert_eq!(wrong, [""; 0]);
    }

    /// The call of an observer to `w::b` fails, and the case passes: `w::c`, which `w::b` calls,
    /// can stop before its write too. The step of `w::a`, which also calls it, has no event.
    #[test]
    fn a_failed_event_is_no_proof_of_what_its_target_calls() {
        const ALL: &[u32] = &[20, 21, 22];
        for (name, function, failed, in_a, in_event, grade) in [
            (
                "no event failed",
                "x::saved",
                None,
                &[][..],
                ALL,
                "confirmed",
            ),
            ("the event", "x::saved", Some("w::b"), &[], ALL, "declared"),
            (
                "and another case",
                "x::saved",
                Some("w::b"),
                ALL,
                ALL,
                "declared",
            ),
            (
                "not in the event",
                "x::saved",
                Some("w::b"),
                ALL,
                &[],
                "confirmed",
            ),
            // The case of the target, which can make the event too.
            ("its own source", "w::b", Some("w::b"), &[], ALL, "declared"),
            // The case of a function of the worker that makes the event, and calls it too.
            ("an own source", "w::d", Some("w::b"), &[], ALL, "declared"),
            (
                "not of its caller",
                "x::saved",
                Some("w::d"),
                &[],
                ALL,
                "confirmed",
            ),
        ] {
            let checked = with_private(in_a, |plan, run| {
                plan.sites[0].functions = ["w::a", "w::b", "w::d"].map(String::from).into();
                let handlers = plan.handlers.as_mut().expect("handlers");
                handlers.insert("w::d".into(), vec![("w.ts".into(), 14, 14)]);
                run.start.mine.insert("w::d".into());
                run.catalog.insert("w::d".into(), Json::Object(Obj::new()));
                plan.cases[1].function = function.into();
                run.runs[1].function = function.into();
                also_ran(run, 1, in_event, true);
                plan.observing = vec![Observer {
                    source: "x::saved".into(),
                    target: "w::b".into(),
                    file: "w.ts".into(),
                    line: 9,
                    args: String::new(),
                    functions: Vec::new(),
                }];
                let why = "a call of its observer failed with `E`";
                run.refusals.events = failed
                    .map(|id| (id.into(), why.into()))
                    .into_iter()
                    .collect();
            });
            assert_eq!(entry_of(&checked, "w::c").0, grade, "{name}");
            let text = "w::c: w::b calls it, and a call of its observer failed with `E`. ";
            let has_it = checked.warnings.iter().any(|w| w.starts_with(text));
            assert_eq!(
                has_it,
                grade == "declared",
                "{name}: {:?}",
                checked.warnings
            );
            // `w::a` has a case that passes. Its chain has the grade of `w::c`.
            let (of_a, items) = entry_of(&checked, "w::a");
            assert_eq!(of_a, "confirmed", "{name}");
            let from = format!(r#""from": {{"function": "w::c", "grade": "{grade}"}}"#);
            assert!(items.contains(&from), "{name}: {items}");
        }
    }

    /// `w::c` states no effect here.
    #[test]
    fn a_run_that_does_not_show_a_function_with_no_effect_leaves_it_unknown() {
        type Change = fn(&mut Plan, &mut Observed);
        const ALL: &[u32] = &[20, 21, 22];
        /// `w::a` states the write that its step saw.
        fn with_write(plan: &mut Plan, run: &mut Observed) {
            plan.types.push(Found {
                line: 13,
                lines: (13, 13),
                effect: Some(obj(r#"{"kind": "write", "file": "/work/x"}"#)),
                functions: vec!["w::a".into()],
                ..plan.types[0].clone()
            });
            run.runs[0].step.files = vec![FileChange {
                access: "write".into(),
                path: "/work/x".into(),
                detail: "created".into(),
            }];
        }
        /// `w::c` is a handler on the line 20 that calls the helper of `w::a` on 30.
        fn shared_helper(plan: &mut Plan, run: &mut Observed) {
            let handlers = plan.handlers.as_mut().expect("handlers");
            let helper = ("w.ts".to_string(), 30, 30);
            let parts = vec![("w.ts".into(), 20, 20), helper.clone()];
            handlers.insert("w::c".into(), parts);
            handlers.get_mut("w::a").expect("w::a").push(helper);
            also_ran(run, 0, &[], true);
        }
        /// `w::c` registers an observer: an item in its list, and no call.
        fn observer_in_c(plan: &mut Plan, _: &mut Observed) {
            plan.observing = vec![Observer {
                source: "x::saved".into(),
                target: "w::b".into(),
                file: "w.ts".into(),
                line: 21,
                args: String::new(),
                functions: vec!["w::c".into()],
            }];
        }
        /// The code of `w::a` runs the handler of `w::c`, and nobody calls its id.
        fn only_in_code(plan: &mut Plan, _: &mut Observed) {
            let handlers = plan.handlers.as_mut().expect("handlers");
            let of_c = handlers["w::c"].clone();
            handlers.get_mut("w::a").expect("w::a").extend(of_c);
            plan.sites.clear();
        }
        fn called_by(plan: &mut Plan, ids: &[&str]) {
            plan.sites = vec![Call {
                file: "w.ts".into(),
                line: 15,
                target: Some("w::c".into()),
                how: "fixed text".into(),
                text: "\"w::c\"".into(),
                functions: ids.iter().map(|id| id.to_string()).collect(),
            }];
        }
        fn no_case_of_it(plan: &mut Plan, run: &mut Observed) {
            plan.cases.truncate(2);
            run.runs.truncate(2);
        }
        let cases: [(&str, &str, &[u32], Change); 22] = [
            ("its case and its caller", "confirmed", ALL, |_, _| {}),
            ("a write of its caller", "declared", ALL, with_write),
            (
                "and the run without the mocks fails before it",
                "declared",
                ALL,
                |plan, run| {
                    with_write(plan, run);
                    plan.cases[0].mocks = vec![obj(r#"{"type": "http", "host": "x", "port": 80}"#)];
                    let mut failed = run.runs[0].clone();
                    failed.step.ok = false;
                    failed.step.files.clear();
                    run.runs[0].with_mocks = true;
                    let last = run.runs[2].step.snapshot.as_ref().expect("lines");
                    let total = last.total.clone();
                    failed.step.snapshot.as_mut().expect("lines").total = total;
                    run.runs.push(failed);
                },
            ),
            (
                "only the code of `w::a` runs it",
                "unknown",
                ALL,
                only_in_code,
            ),
            (
                "and it has no case of its own",
                "unknown",
                ALL,
                |plan, run| {
                    only_in_code(plan, run);
                    no_case_of_it(plan, run);
                },
            ),
            (
                "`w::b` runs two of its lines by its id, and the code of `w::a` runs each",
                "unknown",
                ALL,
                |plan, run| {
                    only_in_code(plan, run);
                    called_by(plan, &["w::b"]);
                    also_ran(run, 1, &[20, 21], false);
                },
            ),
            (
                "the start ran it, the code of `w::a` runs it, and `w::b` can call it",
                "unknown",
                ALL,
                |plan, run| {
                    only_in_code(plan, run);
                    no_case_of_it(plan, run);
                    called_by(plan, &["w::b"]);
                    also_ran(run, 0, &[], true);
                    let start = run.start.step.snapshot.as_mut().expect("lines");
                    start.last.get_mut("w.ts").expect("w.ts").extend([21, 22]);
                },
            ),
            (
                "a write with no type in another case that runs its helper",
                "unknown",
                &[20, 21, 22, 30],
                |plan, run| {
                    let handlers = plan.handlers.as_mut().expect("handlers");
                    let helper = ("w.ts".to_string(), 30, 30);
                    handlers.get_mut("w::c").expect("w::c").push(helper.clone());
                    handlers.get_mut("w::b").expect("w::b").push(helper);
                    also_ran(run, 1, &[30], false);
                    run.runs[1].step.files = vec![FileChange {
                        access: "write".into(),
                        path: "/work/x".into(),
                        detail: "created".into(),
                    }];
                },
            ),
            (
                "a write of its caller, and another case runs its helper",
                "declared",
                &[20, 21, 22, 30],
                |plan, run| {
                    with_write(plan, run);
                    let handlers = plan.handlers.as_mut().expect("handlers");
                    let helper = ("w.ts".to_string(), 30, 30);
                    handlers.get_mut("w::c").expect("w::c").push(helper.clone());
                    handlers.get_mut("w::b").expect("w::b").push(helper);
                    called_by(plan, &["w::a", "w::b"]);
                    also_ran(run, 1, ALL, true);
                    let mut case = plan.cases[1].clone();
                    (case.function, case.name) = ("w::e".into(), "w::e".into());
                    plan.cases.push(case);
                    let mut other = run.runs[1].clone();
                    (other.function, other.case) = ("w::e".into(), "w::e".into());
                    let last = &mut other.step.snapshot.as_mut().expect("lines").last;
                    last.insert("w.ts".into(), vec![30]);
                    run.runs.push(other);
                },
            ),
            (
                "`w::a` calls it, and a loop runs it in the case of `w::b`",
                "unknown",
                ALL,
                |_, run| {
                    also_ran(run, 0, &[], true);
                    also_ran(run, 1, ALL, true);
                },
            ),
            (
                "it registers an observer, and it has no case",
                "declared",
                ALL,
                |plan, run| {
                    observer_in_c(plan, run);
                    no_case_of_it(plan, run);
                },
            ),
            (
                "and also a case with no effect",
                "confirmed",
                ALL,
                |plan, run| {
                    with_write(plan, run);
                    plan.sites[0].functions.push("w::b".into());
                    also_ran(run, 1, ALL, true);
                },
            ),
            (
                "which does not run each line",
                "declared",
                ALL,
                |plan, run| {
                    with_write(plan, run);
                    plan.sites[0].functions.push("w::b".into());
                    also_ran(run, 1, &[20, 21], true);
                },
            ),
            (
                "a loop runs it in the case of `w::b`",
                "unknown",
                &[],
                |_, run| {
                    also_ran(run, 0, &[], true);
                    also_ran(run, 1, ALL, true);
                },
            ),
            (
                "a write with no type in another case",
                "unknown",
                ALL,
                |_, run| {
                    also_ran(run, 1, ALL, true);
                    run.runs[1].step.files = vec![FileChange {
                        access: "write".into(),
                        path: "/work/x".into(),
                        detail: "created".into(),
                    }];
                },
            ),
            (
                "a loop runs its helper, not its handler",
                "unknown",
                &[30],
                |plan, _| {
                    let parts = vec![("w.ts".into(), 20, 20), ("w.ts".into(), 30, 30)];
                    let handlers = plan.handlers.as_mut().expect("handlers");
                    handlers.insert("w::c".into(), parts);
                },
            ),
            (
                "a case runs its helper, and the start ran the line of its handler",
                "unknown",
                &[30],
                shared_helper,
            ),
            (
                "and it has no case of its own",
                "unknown",
                &[30],
                |plan, run| {
                    shared_helper(plan, run);
                    no_case_of_it(plan, run);
                },
            ),
            (
                "and only it has the helper",
                "declared",
                &[30],
                |plan, run| {
                    shared_helper(plan, run);
                    let handlers = plan.handlers.as_mut().expect("handlers");
                    handlers.get_mut("w::a").expect("w::a").pop();
                },
            ),
            (
                "and no code of `w::a` calls it",
                "unknown",
                &[30],
                |plan, run| {
                    shared_helper(plan, run);
                    let handlers = plan.handlers.as_mut().expect("handlers");
                    handlers.get_mut("w::a").expect("w::a").pop();
                    plan.sites.clear();
                },
            ),
            (
                "it ran in full at the start, and no case calls it",
                "unknown",
                &[],
                |plan, run| {
                    plan.cases.truncate(2);
                    run.runs.truncate(2);
                    also_ran(run, 0, &[], true);
                },
            ),
            (
                "a loop runs it while the engine refuses the case of `w::b`",
                "unknown",
                &[],
                |plan, run| {
                    let private = Json::Object(obj(r#"{"private": true}"#));
                    run.catalog.insert("w::b".into(), private);
                    plan.cases.truncate(2);
                    run.runs.truncate(2);
                    also_ran(run, 1, ALL, false);
                    let step = &mut run.runs[1].step;
                    (step.ok, step.refused) = (false, true);
                    let total = &mut step.snapshot.as_mut().expect("lines").total;
                    total.insert("w.ts".into(), FileTotal::default());
                },
            ),
        ];
        let mut wrong = Vec::new();
        for (name, grade, ran, change) in cases {
            let checked = with_private(ran, |plan, run| {
                plan.types.retain(|t| t.line != 21);
                change(plan, run);
            });
            let of_c = |text: &&String| text.starts_with("w::c: ");
            let needs = checked.warnings.iter().filter(of_c);
            let needs = needs.filter(|w| w.contains(super::super::list::NEEDS_CASE));
            let errors = checked.error_texts();
            let found = (
                entry_of(&checked, "w::c").0,
                errors.iter().any(|error| error.starts_with("w::c: ")),
                needs.count(),
            );
            let needs = name == "it registers an observer, and it has no case";
            if found != (grade.into(), grade == "unknown", usize::from(needs)) {
                wrong.push((name, found));
                continue;
            }
            if ["a write of its caller", "which does not run each line"].contains(&name) {
                assert_eq!(no_proof(&checked), Some(NOT_TOLD), "{name}");
            }
        }
        assert_eq!(wrong, []);
        // One with a call in its code keeps the ERROR of the check that cannot read it.
        let checked = with_private(ALL, |plan, run| {
            plan.types.clear();
            plan.sites.push(Call {
                line: 21,
                target: Some("x::y".into()),
                functions: vec!["w::c".into()],
                ..plan.sites[0].clone()
            });
            no_case_of_it(plan, run);
        });
        assert_eq!(entry_of(&checked, "w::c").0, "unknown");
        // One that states an effect keeps its proof in a step with nothing else, and not in one with a
        // use that it does not list.
        assert_eq!(
            entry_of(&with_private(ALL, |_, _| {}), "w::c").0,
            "confirmed"
        );
        let checked = with_private(ALL, with_write);
        assert_eq!(entry_of(&checked, "w::c").0, "declared");
        // Not for a helper that another function has too: the write can be one of the helper.
        let with_helper = |write: bool| {
            let checked = with_private(&[20, 21, 22, 30], |plan, run| {
                let handlers = plan.handlers.as_mut().expect("handlers");
                for id in ["w::b", "w::c"] {
                    let parts = handlers.get_mut(id).expect("a function");
                    parts.push(("w.ts".into(), 30, 30));
                }
                if write {
                    with_write(plan, run);
                }
            });
            entry_of(&checked, "w::c").0
        };
        assert_eq!(with_helper(false), "confirmed");
        assert_eq!(with_helper(true), "declared");
    }

    fn db() -> Vec<Flow> {
        vec![Flow {
            protocol: "tcp".into(),
            host: "db".into(),
            port: 5432,
            action: "allowed".into(),
            count: 1,
        }]
    }

    /// The errors and the warnings of a run where `w::a` states a write to `db`.
    fn checked(start: Step, refused: Step) -> (Vec<String>, Vec<String>) {
        let (mut plan, observed) = recorded(&["w::a"], start, vec![refused, step(&[]), step(&[])]);
        plan.types = vec![Found {
            file: "w.ts".into(),
            line: 1,
            lines: (1, 1),
            text: "Write<X>".into(),
            effect: Some(obj(
                r#"{"kind": "write", "table": "x", "host": "db", "port": 5432}"#,
            )),
            why: String::new(),
            functions: vec!["w::a".into()],
        }];
        let checked =
            futures::executor::block_on(check(&plan, &mut Replay::new(observed))).expect("run");
        (checked.error_texts(), checked.warnings)
    }

    /// The function can run in the background while the engine refuses its call: its
    /// types explain what the step sees, and only what that step sees.
    #[test]
    fn a_type_of_the_function_explains_its_refused_step_only() {
        let flow = || Step {
            found: db(),
            ..Step::default()
        };
        let refused = Step {
            found: db(),
            ..failed(&[], true)
        };
        let (errors, warnings) = checked(Step::default(), refused.clone());
        assert!(errors.is_empty(), "{errors:?}");
        assert!(
            warnings.iter().any(|w| w.contains("tcp db:5432")),
            "{warnings:?}"
        );
        let (errors, _) = checked(flow(), refused);
        assert!(errors.iter().any(|e| e.starts_with("start:")), "{errors:?}");
    }

    fn ran(lines: &[u32]) -> Option<Snapshot> {
        Some(Snapshot {
            last: BTreeMap::from([("w.ts".to_string(), lines.to_vec())]),
            ..Snapshot::default()
        })
    }

    /// Two refused steps see one flow, and the line of the type of the start ran in only
    /// one: the other has no explanation.
    #[test]
    fn each_refused_step_is_judged_by_itself() {
        let seen = |lines| Step {
            found: db(),
            snapshot: ran(lines),
            ..failed(&[], true)
        };
        let explained_at_start = Step {
            found: db(),
            snapshot: ran(&[28]),
            ..Step::default()
        };
        let cases = [
            (Step::default(), seen(&[28]), seen(&[])),
            (Step::default(), seen(&[]), seen(&[28])),
            // The start step explains it, the refused step does not.
            (explained_at_start, seen(&[]), step(&[])),
        ];
        for (start, first, second) in cases {
            let steps = vec![first, second, step(&[])];
            let (mut plan, observed) = recorded(&["w::a", "w::b"], start, steps);
            plan.types = vec![Found {
                file: "w.ts".into(),
                line: 28,
                lines: (28, 28),
                text: "Write<X>".into(),
                effect: Some(obj(
                    r#"{"kind": "write", "table": "x", "host": "db", "port": 5432}"#,
                )),
                why: String::new(),
                functions: vec![START.into()],
            }];
            let checked =
                futures::executor::block_on(check(&plan, &mut Replay::new(observed))).expect("run");
            let errors = checked.error_texts();
            assert!(errors.iter().any(|e| e.starts_with("start:")), "{errors:?}");
        }
    }

    #[test]
    fn a_refused_step_with_a_refused_connection_is_stopped() {
        let mut flows = db();
        flows[0].action = "refused".into();
        let refused = Step {
            found: flows,
            ..failed(&[], true)
        };
        let run = replayed(&["w::a"], vec![refused, step(&[]), step(&[])]);
        assert!(run.functions["w::a"].stopped);
    }

    /// The engine did not give the case to the handler: other code made the call.
    #[test]
    fn a_call_in_a_refused_step_is_not_of_its_function() {
        for is_refused in [false, true] {
            let first = Step {
                calls: vec!["x::y".into()],
                ..failed(&[], is_refused)
            };
            let run = replayed(&["w::a"], vec![first, step(&[]), step(&[])]);
            assert_eq!(run.faults.calls_of("w::a").is_empty(), is_refused);
        }
    }

    #[test]
    fn a_refused_case_with_mocks_compares_its_two_runs() {
        let run = |lines: &[u32], used: &[usize]| Step {
            snapshot: ran(lines),
            used: used.to_vec(),
            ..failed(&[], true)
        };
        for (second, lines, warnings) in [(&[24, 25][..], 1, 0), (&[24], 0, 1)] {
            let (mut plan, mut observed) = recorded(&["w::a"], Step::default(), vec![]);
            let steps = [run(second, &[0]), step(&[]), step(&[]), run(&[24], &[])];
            plan.cases[0].mocks = vec![obj(r#"{"type": "tcp", "host": "db", "port": 1}"#)];
            observed.cases = plan.cases.clone();
            observed.runs = [
                ("w::a", true),
                ("w::b", false),
                ("w::c", false),
                ("w::a", false),
            ]
            .into_iter()
            .zip(steps)
            .map(|((id, with_mocks), step)| Recorded {
                function: id.into(),
                case: id.into(),
                with_mocks,
                step,
            })
            .collect();
            let run = futures::executor::block_on(run_cases(&plan, &mut Replay::new(observed)))
                .expect("run");
            let function = &run.functions["w::a"];
            let mocks = function.mocks.as_ref().expect("mocks");
            assert_eq!(mocks.new_lines.len(), lines, "{second:?}");
            assert_eq!(mocks.used, 1);
            assert_eq!(function.warnings.len(), warnings, "{:?}", function.warnings);
        }
    }

    #[test]
    fn a_copied_call_is_marked_as_copied() {
        let by_c = ("state::claim", Some("w::c"));
        let run = replayed(&[], vec![step(&[by_c]), step(&[]), step(&[])]);
        let claim = Thing::Call("state::claim".into());
        assert!(run.functions["w::c"].copied.contains(&claim));
        assert!(run.functions["w::a"].copied.is_empty());
        // Its own step also had it: then it is not only a copy.
        let run = replayed(&[], vec![step(&[by_c]), step(&[]), step(&[by_c])]);
        assert!(run.functions["w::c"].copied.is_empty());
    }
}
