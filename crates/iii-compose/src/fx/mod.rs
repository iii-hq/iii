// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `fx::check`: the boundary test of a worker. It runs the cases of the worker,
//! sees what each call did (connections, writes, calls), and checks each thing
//! against the effect types in the source.
//!
//! A port of `check` of the demo `validate.py`, with its output: the list
//! (`effects.json`) and the `interface.json` of the worker, byte for byte.
//!
//! ```text
//! target  the worker folder, its manifest, its compose entry, its cases
//! boundary where the workers run: a VM, or a jail on Linux without KVM
//! clients the library worker-clients: the names that the scan reads, its stale files, its VM files
//! sidecar what a case gives beside its payload: `metadata` and `baggage`
//! take    the values that a case takes from the answers of earlier cases
//! hide    the values that a case took, in what the check writes
//! repeat  a large text in the payload of a case, for the size limits of a worker
//! observe the observers of the check: `observe` of cases.json
//! mocks   the listeners of the http and tcp mocks, the function and file mocks
//! fixtures the list `fixtures` of cases.json: the real servers of the cases
//! postgres a real test Postgres for the cases, one of `fixtures`
//! service  a real server from an image, one of `fixtures`
//! caller  who calls the function of a case: the check, or an observer of the check
//! call_faults  a call of the worker that fails, and a restart of the engine as the worker sees it
//! peer    the worker under test a second time, on its own engine, one of `fixtures`
//! faults  an operation of the worker that fails, or that waits while the check does something
//! build   the host build of a worker for the Linux of the VM
//! env     what the check passes on of the env of the daemon: named variables only
//! error   the errors of the check, each with its code
//! places  the place of a type that names a key (an env, a key of the configuration)
//! run     the Driver (VMs, or a replay) and the run of the cases
//! stack   the engine, the sandbox adapter and the client of the check; the records
//! judge   what a call did, against the types of its function
//! databases what the test databases saw, against the table effects of a function
//! list    the list of the worker, and its interface (with `from` items)
//! source  the files that the interface depends on (`source`), with their hashes
//! json    an ordered JSON value, and the text of Python's json module
//! gate    the one way of a host file to a VM: which files, and their archive
//! npm_lock the lock of npm in that archive: the path of the library as npm makes it in the VM
//! vm      one worker in its VM: upload, install, start, the disk, the coverage
//! live    the live Driver: the build, the stack and a VM for each worker
//! report  the progress rows and the end report of the demo
//! generate `fx::generate`: the typed client library, from the interfaces
//! effect sets   `fx::allowed_effects`: read-only effect set and call previews from local Compose interfaces
//! seal    the seal of a worker: its network and mounts, from its interface (pure)
//! sealed_calls the engine calls that the seal refuses: a warning
//! trust   who compose trusts: the ceiling of the grade of each worker it starts (`III_FX`)
//! verify  `verify=true`: the compare with the file, `fx.stale`, the relink with no run
//! ```
//!
//! The function: the request, the folder of the worker, one check of a
//! folder at a time, the operation of the daemon, and `interface.json`
//! in its format: an ERROR makes its function `unknown`, and the check
//! writes the file and answers with its `errors`. With `verify=true` it
//! writes nothing: it compares its bytes with the file (see [`verify`]).

pub mod acts;
pub mod allowed_effects;
pub mod boundary;
pub mod build;
pub mod builder;
pub mod call_faults;
pub mod caller;
pub mod clients;
pub mod databases;
pub mod dependents;
pub mod env;
pub mod error;
pub mod faults;
pub mod fixtures;
pub mod gate;
pub mod generate;
mod helpers;
pub mod hide;
mod includes;
pub mod json;
pub mod judge;
pub mod laws;
pub mod list;
pub mod live;
pub mod loopback;
pub mod mocks;
mod npm_lock;
pub mod observe;
mod own;
pub mod peer;
pub mod placed;
pub mod places;
pub mod postgres;
pub(crate) mod proof;
pub mod refusals;
pub mod repeat;
pub mod report;
pub mod run;
pub mod run_mocks;
pub mod runs;
pub mod seal;
pub mod sealed_calls;
pub mod service;
pub mod shared;
pub mod sidecar;
pub mod source;
pub mod stack;
pub mod start;
pub mod take;
pub mod target;
#[cfg(test)]
mod testing;
pub mod trust;
pub mod verify;
pub mod vm;

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use futures::FutureExt;
use iii_sdk::{OutputStream, RegisterFunction};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::caller_report::{CallerReport, CallerTerminal, Ending};
use crate::daemon::Daemon;
use crate::error::ComposeError;
use crate::operation::{Operation, OperationStatus, Subscription};
use boundary::{Boundary, SandboxChoice};
use error::FxError;
use json::{Json, py_str};
use list::Checked;
use report::Progress;
use verify::Stale;

/// The id of the function.
pub const FUNCTION_ID: &str = "fx::check";

/// A check runs VMs and builds: the caller waits up to an hour.
const TIMEOUT_MS: u64 = 3_600_000;

const DESCRIPTION: &str = "Check the effects of a worker. It builds the worker, runs it and the \
workers of its compose run, each in its own microVM (or a jail on a Linux host without KVM) on an \
engine of the check, calls each case of its cases.json, and records each connection, disk write and \
call. It writes interface.json in the worker folder. An ERROR makes its function `unknown` in the \
file, and the result lists it in `errors`. With verify=true it writes nothing: it compares its bytes \
with interface.json, and a difference is FX_STALE with the diff (fx.stale of iii.worker.yaml: \
refuse, warn or ignore).";

/// The request of `fx::check`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CheckRequest {
    /// The worker folder, with its `iii.worker.yaml` and `cases.json`. A relative path is
    /// relative to the folder of the compose file of the check, else to the daemon's working
    /// folder.
    pub path: String,
    /// The compose file that runs the worker, with its dependencies and dependents. Default: the
    /// daemon's own file. A relative file is relative to the daemon's working folder. With no
    /// file, or no entry whose `path://` is the folder, the worker runs alone.
    pub file: Option<String>,
    /// Write nothing: compare the bytes of the check with `interface.json`. A difference is
    /// `FX_STALE`, with the diff, unless `fx.stale` of `iii.worker.yaml` is `warn` or `ignore`.
    /// When the `source` and the `build` of the file are the folder now, no case runs: the
    /// check makes only the `from` items again, from the files of the other workers.
    pub verify: bool,
    /// With `verify`: run the cases even when the `source` and the `build` are the folder now.
    pub full: bool,
    /// The id of the operation, so `compose::cancel` can stop the check.
    pub operation_id: Option<String>,
    /// The stream the report is written into, as text, when the check ended.
    pub stdout: Option<OutputStream>,
    /// The stream the progress is drawn into, and the report too without `stdout`.
    pub stderr: Option<OutputStream>,
    /// What `iii call` says of its terminal.
    pub terminal: Option<CallerTerminal>,
    /// Where the workers run: `vm`, `jail`, or `auto` (default): a VM when the host runs one,
    /// else a jail when the sandbox adapter offers one.
    pub sandbox: SandboxChoice,
}

/// What `fx::check` answers.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CheckResult {
    pub worker: String,
    /// The worker folder, absolute.
    pub path: PathBuf,
    /// The `interface.json` that the check wrote, or compared with `verify`.
    pub interface: PathBuf,
    /// The new bytes differ from the file before. Always false with `verify`.
    pub changed: bool,
    /// With `verify`: the bytes of the check differ from the file (`fx.stale: warn`).
    pub stale: bool,
    /// With `verify` and a stale file: the unified diff from the file to the bytes of the check.
    pub diff: Option<String>,
    /// With `verify`: no case ran. The `source` and the `build` of the file are the folder
    /// now, and the check made only the `from` items again. `cases` is 0, `list` is `null`.
    pub relinked: bool,
    /// Each ERROR of the check. Its functions are `unknown` in the file.
    pub errors: Vec<String>,
    pub functions: Vec<FunctionResult>,
    /// The lines of the worker and the ones that ran. None for a worker with no source.
    pub coverage: Option<CoverageResult>,
    pub warnings: Vec<String>,
    /// The list of the worker: what the demo wrote to `effects.json`.
    pub list: Value,
    /// `vm` or `jail`: where the workers of the check ran. `interface.json` does not name it.
    pub boundary: Option<Boundary>,
    /// The `fx.stale` of a check with `verify`, for the end line.
    #[serde(skip)]
    #[schemars(skip)]
    verified: Option<Stale>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct FunctionResult {
    pub id: String,
    /// `confirmed`, `declared`, or `unknown` (no source, or an ERROR).
    pub grade: String,
    pub cases: u64,
    /// A case ended at a refused connection or a request with no mock.
    pub stopped: bool,
    /// The lines of each file that no case ran.
    pub not_reached: Value,
    /// The lines that ran only in a case with a fault that the check made: the case, the file and
    /// the lines.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub with_faults: Vec<Value>,
    /// What the check did not see, one text for each table of a database: the function is at
    /// most `declared`.
    pub not_seen: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CoverageResult {
    pub tool: String,
    pub lines: u64,
    pub ran: u64,
}

/// Where the relative paths of a request start: the daemon's compose file,
/// and its working folder.
#[derive(Clone, Debug)]
pub struct Place {
    pub compose: Option<PathBuf>,
    pub working: PathBuf,
}

/// What runs the check of a folder: the VMs, or a replay in a test.
pub trait Bench: Send + Sync + 'static {
    /// `sandbox`: where the request asks the workers to run.
    fn check(
        &self,
        folder: &Path,
        compose: Option<&Path>,
        sandbox: SandboxChoice,
        progress: &Progress,
    ) -> impl Future<Output = Result<Checked, FxError>> + Send;
}

/// The check in VMs.
#[derive(Clone, Debug, Default)]
pub struct LiveBench(pub live::Settings);

impl Bench for LiveBench {
    fn check(
        &self,
        folder: &Path,
        compose: Option<&Path>,
        sandbox: SandboxChoice,
        progress: &Progress,
    ) -> impl Future<Output = Result<Checked, FxError>> + Send {
        live::check(folder, compose, &self.0, sandbox, progress)
    }
}

/// The folders that a check runs on now.
static RUNNING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

/// The guard of `mutex`, also after a panic of one that held it.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One check of a folder at a time: the folder is free again on drop.
struct Running(PathBuf);

impl Running {
    fn take(folder: &Path) -> Result<Running, FxError> {
        let mut running = lock(&RUNNING);
        if !running.insert(folder.to_path_buf()) {
            return Err(FxError::Busy {
                path: folder.to_path_buf(),
            });
        }
        Ok(Running(folder.to_path_buf()))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        lock(&RUNNING).remove(&self.0);
    }
}

/// The check of a request: the folder, the bench, the report, the file.
pub async fn check_request<B: Bench>(
    request: &CheckRequest,
    place: &Place,
    bench: &B,
    progress: &Progress,
) -> Result<CheckResult, FxError> {
    let compose = match request.file.as_deref().filter(|f| !f.trim().is_empty()) {
        Some(file) => {
            let file = target::resolve_path(file, &place.working);
            if !file.is_file() {
                return Err(FxError::bad(format!(
                    "the compose file {} is not there.",
                    file.display()
                )));
            }
            Some(file)
        }
        None => place.compose.clone(),
    };
    // As compose loads it: a relative worker path starts at the folder of the
    // file itself, not of a link to it.
    let compose = compose.map(|file| std::fs::canonicalize(&file).unwrap_or(file));
    let base = target::base_dir(compose.as_deref(), &place.working);
    let folder = target::worker_folder(&request.path, &base)?;
    let _running = Running::take(&folder)?;
    let file = folder.join(target::INTERFACE_FILE);
    if request.verify {
        return verify_folder(request, folder, file, compose.as_deref(), bench, progress).await;
    }
    let checked = bench
        .check(&folder, compose.as_deref(), request.sandbox, progress)
        .await?;
    let worker = checked.list.get("worker").map(py_str).unwrap_or_default();
    progress.lines(&worker, &report_lines(&checked));
    let text = checked.interface_text();
    let changed = write_new(&file, &text)?;
    proof::note_checked(&text);
    Ok(result_of(worker, folder, file, changed, checked))
}

/// The check of a request with `verify`: it writes nothing. The relink when
/// the source and the build of the file are the folder now, else the run of
/// the bench; then the compare, as `fx.stale` says.
async fn verify_folder<B: Bench>(
    request: &CheckRequest,
    folder: PathBuf,
    file: PathBuf,
    compose: Option<&Path>,
    bench: &B,
    progress: &Progress,
) -> Result<CheckResult, FxError> {
    let manifest = target::read_manifest(&folder)?.unwrap_or_default();
    let committed = match std::fs::read(&file) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(FxError::bad(format!(
                "cannot read {}: {error}",
                file.display()
            )));
        }
    };
    let relinked = match committed.as_deref() {
        Some(bytes) if !request.full => verify::relinked(&folder, compose, bytes, progress).await?,
        _ => None,
    };
    let (checked, relinked) = match relinked {
        Some((checked, fixtures)) => {
            let worker = checked
                .interface
                .get("worker")
                .map(py_str)
                .unwrap_or_default();
            let mut lines = vec![format!(
                "relinked: the source and the build of {} are the folder now; no case ran.",
                target::INTERFACE_FILE
            )];
            lines.extend(report::check_lines(
                &checked.error_texts(),
                &checked.warnings,
            ));
            progress.lines(&worker, &lines);
            (checked, Some((worker, fixtures)))
        }
        None => (
            bench
                .check(&folder, compose, request.sandbox, progress)
                .await?,
            None,
        ),
    };
    let functions = relinked
        .as_ref()
        .map(|(_, fixtures)| interface_functions(&checked, *fixtures));
    let worker = match relinked {
        Some((worker, _)) => worker,
        None => {
            let worker = checked.list.get("worker").map(py_str).unwrap_or_default();
            progress.lines(&worker, &report_lines(&checked));
            worker
        }
    };
    let text = checked.interface_text();
    let old = committed.unwrap_or_default();
    let stale = manifest.stale != Stale::Ignore && old != text.as_bytes();
    let diff = stale.then(|| {
        let name = file.display().to_string();
        verify::diff(&String::from_utf8_lossy(&old), &text, &name)
    });
    if let (Stale::Refuse, Some(diff)) = (manifest.stale, &diff) {
        return Err(FxError::Stale(format!(
            "{} is not what the check makes (fx.stale: refuse). `iii call fx::check path={}` \
             writes it.\n{diff}",
            file.display(),
            folder.display()
        )));
    }
    let mut result = result_of(worker, folder, file, false, checked);
    if stale {
        result.warnings.push(format!(
            "{} is not what the check makes (fx.stale: warn): see `diff`.",
            result.interface.display()
        ));
    }
    if let Some(functions) = functions {
        result.relinked = true;
        result.list = Value::Null;
        result.functions = functions;
    }
    result.stale = stale;
    result.diff = diff;
    result.verified = Some(manifest.stale);
    Ok(result)
}

/// The report of a run of the cases, and the line of its boundary.
fn report_lines(checked: &Checked) -> Vec<String> {
    let mut lines = report::report(checked);
    if let Some(chosen) = &checked.boundary {
        lines.extend([String::new(), chosen.line()]);
    }
    lines
}

/// Writes `text` to `file` when it differs from its bytes, through a temp file
/// in its folder. True when it wrote.
pub(crate) fn write_new(file: &Path, text: &str) -> Result<bool, FxError> {
    write_new_with(file, text, |temp, text| std::fs::write(temp, text))
}

/// [`write_new`] with the write of the temp file given.
fn write_new_with(
    file: &Path,
    text: &str,
    write: impl FnOnce(&Path, &str) -> std::io::Result<()>,
) -> Result<bool, FxError> {
    if std::fs::read(file).is_ok_and(|old| old == text.as_bytes()) {
        return Ok(false);
    }
    let failed =
        |error: std::io::Error| FxError::bad(format!("cannot write {}: {error}", file.display()));
    // A short name in the same folder: a long file name plus a UUID can pass
    // the length limit of a name (255 bytes).
    let temp = file.with_file_name(format!(".iii-tmp-{}", uuid::Uuid::new_v4()));
    // Any write that fails removes its part of a file.
    let removed = |error| {
        let _ = std::fs::remove_file(&temp);
        failed(error)
    };
    write(&temp, text).map_err(removed)?;
    std::fs::rename(&temp, file).map_err(removed)?;
    Ok(true)
}

fn number(value: Option<&Json>) -> u64 {
    value.and_then(Json::as_i64).map_or(0, |n| n.max(0) as u64)
}

fn result_of(
    worker: String,
    path: PathBuf,
    interface: PathBuf,
    changed: bool,
    mut checked: Checked,
) -> CheckResult {
    checked.give_grades();
    let functions = checked
        .list
        .get("functions")
        .and_then(Json::as_obj)
        .into_iter()
        .flatten()
        .filter(|(id, _)| id.as_str() != iii_fx_scan::START)
        .filter_map(|(id, data)| {
            let data = data.as_obj()?;
            Some(FunctionResult {
                id: id.clone(),
                grade: data.get("grade").map(py_str).unwrap_or_default(),
                cases: number(data.get("cases")),
                stopped: data.get("stopped").is_some_and(Json::truthy),
                not_reached: to_value(data.get("not_reached").unwrap_or(&Json::Null)),
                with_faults: data
                    .get("with_faults")
                    .and_then(Json::as_array)
                    .unwrap_or_default()
                    .iter()
                    .map(to_value)
                    .collect(),
                not_seen: data
                    .get("not_seen")
                    .and_then(Json::as_array)
                    .unwrap_or_default()
                    .iter()
                    .map(py_str)
                    .collect(),
            })
        })
        .map(|mut function| {
            if function.not_reached.is_null() {
                function.not_reached = json!({});
            }
            function
        })
        .collect();
    let coverage = checked
        .list
        .get("coverage")
        .and_then(Json::as_obj)
        .map(|coverage| {
            let files = coverage.get("files").and_then(Json::as_obj);
            let sum = |key: &str| {
                files
                    .into_iter()
                    .flatten()
                    .filter_map(|(_, file)| file.as_obj())
                    .map(|file| number(file.get(key)))
                    .sum()
            };
            CoverageResult {
                tool: coverage.get("tool").map(py_str).unwrap_or_default(),
                lines: sum("lines"),
                ran: sum("ran"),
            }
        });
    CheckResult {
        worker,
        path,
        interface,
        changed,
        stale: false,
        diff: None,
        relinked: false,
        errors: checked.error_texts(),
        functions,
        coverage,
        warnings: checked.warnings,
        list: to_value(&Json::Object(checked.list)),
        boundary: checked.boundary.map(|chosen| chosen.boundary),
        verified: None,
    }
}

/// The functions of a relinked check: the grade of each entry of its
/// interface. No case ran: with `fixtures`, the file does not say what its cases did not show.
fn interface_functions(checked: &Checked, fixtures: bool) -> Vec<FunctionResult> {
    checked
        .interface
        .get("functions")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Json::as_obj)
        .filter_map(|entry| {
            let id = entry.get("id").and_then(Json::as_str)?;
            let grade = entry.get("grade").map(py_str).unwrap_or_default();
            Some(FunctionResult {
                id: id.to_string(),
                grade: checked.grade_of(id, grade),
                cases: 0,
                stopped: false,
                not_reached: json!({}),
                with_faults: Vec::new(),
                not_seen: if fixtures {
                    Vec::new()
                } else {
                    list::not_seen_of(entry).into_iter().collect()
                },
            })
        })
        .collect()
}

fn to_value(value: &Json) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// The function in the daemon
// ---------------------------------------------------------------------------

/// Registers `fx::check` on the daemon's engine.
pub fn register(daemon: &Arc<Daemon>) {
    register_with(daemon, LiveBench::default());
}

/// [`register`] with another [`Bench`], for a test.
pub fn register_with<B: Bench + Clone>(daemon: &Arc<Daemon>, bench: B) {
    use crate::remote::{schema_for_value, with_progress, with_report};
    register_function(
        daemon,
        FUNCTION_ID,
        DESCRIPTION,
        json!({ "default_timeout_ms": TIMEOUT_MS, "idempotent": false }),
        with_report(with_progress(schema_for_value::<CheckRequest>())),
        schema_for_value::<CheckResult>(),
        move |daemon, request| handle(daemon, request, bench.clone()),
    );
}

/// Registers an `fx::*` function on the daemon's engine. `handle` gets the decoded request.
fn register_function<Q, F>(
    daemon: &Arc<Daemon>,
    id: &'static str,
    description: &str,
    metadata: Value,
    request: Option<Value>,
    response: Option<Value>,
    handle: impl Fn(Arc<Daemon>, Q) -> F + Clone + Send + Sync + 'static,
) where
    Q: serde::de::DeserializeOwned + Send + 'static,
    F: Future<Output = Result<Value, iii_sdk::Error>> + Send + 'static,
{
    let shared = Arc::clone(daemon);
    let mut registration = RegisterFunction::new_async(move |input: Value| {
        let daemon = Arc::clone(&shared);
        let request = decode_request::<Q>(id, input);
        let handle = handle.clone();
        async move { handle(daemon, request?).await }
    })
    .description(description)
    .metadata(metadata);
    if let Some(schema) = request {
        registration = registration.request_format(schema);
    }
    if let Some(schema) = response {
        registration = registration.response_format(schema);
    }
    daemon.engine().client().register_function(id, registration);
}

/// The payload of a call to an `fx::*` function as its request, without the engine's caller
/// field (see [`crate::request`]). A request that does not decode is `FX_BAD_REQUEST`.
fn decode_request<T: serde::de::DeserializeOwned>(
    function_id: &str,
    input: Value,
) -> Result<T, iii_sdk::Error> {
    crate::request::decode(function_id, input).map_err(|message| FxError::bad(message).to_remote())
}

/// The compose file of the daemon, unless the request names one (`file`).
pub(crate) async fn place_of(daemon: &Daemon, file: Option<&str>) -> Result<Place, FxError> {
    let working = std::env::current_dir()
        .map_err(|error| FxError::bad(format!("the working folder of the daemon: {error}")))?;
    if file.is_some_and(|f| !f.trim().is_empty()) {
        return Ok(Place {
            compose: None,
            working,
        });
    }
    let compose = match daemon.resolve_file(None).await {
        Ok(file) => Some(target::resolve_path(&file.to_string_lossy(), &working)),
        Err(ComposeError::NoComposeFileHere { .. }) => None,
        Err(error) => return Err(FxError::bad(error.to_string())),
    };
    Ok(Place { compose, working })
}

async fn handle<B: Bench>(
    daemon: Arc<Daemon>,
    mut request: CheckRequest,
    bench: B,
) -> Result<Value, iii_sdk::Error> {
    let stderr = request.stderr.take();
    let stdout = request.stdout.take();
    let report_text = stdout.is_some().then(report::ReportText::default);
    let terminal = request.terminal.take().unwrap_or_default();
    let operation = match request.operation_id.clone() {
        Some(id) => daemon
            .operations
            .create_with_id(id.clone(), 1)
            .await
            .map_err(|_| iii_sdk::Error::Remote {
                code: "OPERATION_ID_ALREADY_EXISTS".into(),
                message: format!("compose operation '{id}' already exists"),
                stacktrace: None,
                details: None,
            })?,
        None => daemon.operations.create(1).await,
    };
    let events = stderr.is_some().then(|| operation.subscribe());
    let title = format!("checking the effects of {}", request.path);
    let place = place_of(&daemon, request.file.as_deref()).await;
    let task = on_own_thread(run_operation(
        Arc::clone(&operation),
        request,
        place,
        bench,
        report_text.clone(),
    ));
    let result = match (stderr, events) {
        (Some(stderr), Some(events)) => {
            let mut report = CallerReport::start(stderr, terminal, title).await;
            let result = followed(&mut report, events, task, &operation).await;
            report.finish(&ending(&result)).await;
            result
        }
        _ => joined(task, &operation).await,
    };
    if let (Some(stdout), Some(text)) = (stdout, report_text) {
        // A caller that left reads no report. The check itself ended.
        let _ = stdout.write(text.take().as_bytes()).await;
        let _ = stdout.close().await;
    }
    result
        .map(|result| serde_json::to_value(result).unwrap_or(Value::Null))
        .map_err(|error| error.to_remote())
}

/// The stack of a main thread, as the thread of a client has.
const STACK: usize = 8 * 1024 * 1024;

/// `work` on a thread of its own, with a runtime of its own. A client has one thread for its
/// connection and all its handlers. A check has long steps with no `await` (the judging of the
/// records of a large worker, for example), and the engine drops a client that is silent too long.
///
/// A panic of `work` drops the sender. When the receiver goes, `work` is dropped.
fn on_own_thread<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> std::io::Result<oneshot::Receiver<T>> {
    let (mut done, result) = oneshot::channel();
    std::thread::Builder::new()
        .name("iii-fx-check".into())
        .stack_size(STACK)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("the runtime of a check");
            let ended = runtime.block_on(async {
                tokio::select! {
                    ended = work => Some(ended),
                    () = done.closed() => None,
                }
            });
            if let Some(ended) = ended {
                let _ = done.send(ended);
            }
            // A cancelled check can leave a scan that nobody waits for.
            runtime.shutdown_background();
        })?;
    Ok(result)
}

/// The end of a check that [`on_own_thread`] started.
type Task = std::io::Result<oneshot::Receiver<Result<CheckResult, FxError>>>;

/// [`joined`], and the lines of the check in `report` until then. Both at one time: a check with no
/// thread says its end only in [`joined`].
async fn followed(
    report: &mut CallerReport,
    events: Subscription,
    task: Task,
    operation: &Operation,
) -> Result<CheckResult, FxError> {
    let follow = report.follow(operation, events);
    tokio::join!(follow, joined(task, operation)).1
}

async fn joined(task: Task, operation: &Operation) -> Result<CheckResult, FxError> {
    let why = match task {
        Ok(task) => match task.await {
            Ok(result) => return result,
            Err(_) => "its thread ended".to_string(),
        },
        Err(error) => error.to_string(),
    };
    let message = format!("the check stopped: {why}");
    operation
        .finish(OperationStatus::Failed, message.clone())
        .await;
    Err(FxError::EngineFailed { message, log: None })
}

fn ending(result: &Result<CheckResult, FxError>) -> Ending {
    let errors = |result: &CheckResult| match result.errors.len() {
        0 => String::new(),
        1 => " with 1 ERROR".into(),
        n => format!(" with {n} ERRORs"),
    };
    match result {
        Ok(result) if result.verified == Some(Stale::Ignore) => Ending::Succeeded(format!(
            "checked {}{}: did not compare {} (fx.stale: ignore)",
            result.worker,
            errors(result),
            result.interface.display()
        )),
        Ok(result) if result.stale => Ending::Succeeded(format!(
            "checked {}{}: {} is not what the check makes (fx.stale: warn)",
            result.worker,
            errors(result),
            result.interface.display()
        )),
        Ok(result) if result.verified.is_some() => Ending::Succeeded(format!(
            "checked {}{}: {} is what the check makes{}",
            result.worker,
            errors(result),
            result.interface.display(),
            if result.relinked {
                " (relinked, no case ran)"
            } else {
                ""
            }
        )),
        Ok(result) if result.changed => Ending::Succeeded(format!(
            "checked {}{}: wrote {}",
            result.worker,
            errors(result),
            result.interface.display()
        )),
        Ok(result) => Ending::Succeeded(format!(
            "checked {}{}: {} did not change",
            result.worker,
            errors(result),
            result.interface.display()
        )),
        Err(FxError::Cancelled) => Ending::Cancelled("the check was cancelled".into()),
        Err(error) => Ending::Failed(format!("the check failed ({})", error.code())),
    }
}

/// The check as one operation: `compose::cancel` stops it, and the end of the
/// operation comes after the last line of its report.
async fn run_operation<B: Bench>(
    operation: Arc<Operation>,
    request: CheckRequest,
    place: Result<Place, FxError>,
    bench: B,
    report: Option<report::ReportText>,
) -> Result<CheckResult, FxError> {
    let progress = Progress::new(Arc::clone(&operation), report);
    let cancelled = cancelled(&operation);
    let work = async {
        let place = place?;
        std::panic::AssertUnwindSafe(check_request(&request, &place, &bench, &progress))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| {
                Err(FxError::EngineFailed {
                    message: "the check stopped on a panic".into(),
                    log: None,
                })
            })
    };
    let result = tokio::select! {
        result = work => result,
        () = cancelled => Err(FxError::Cancelled),
    };
    let (status, detail) = match &result {
        Ok(_) => (OperationStatus::Succeeded, "checked".to_string()),
        Err(FxError::Cancelled) => (
            OperationStatus::Cancelled,
            "operation cancelled".to_string(),
        ),
        Err(error) => (OperationStatus::Failed, error.code().to_string()),
    };
    operation.finish(status, detail).await;
    result
}

/// Resolves when the operation is cancelled; never when it is not.
async fn cancelled(operation: &Operation) {
    let mut cancel = operation.cancellation();
    if cancel.wait_for(|cancelled| *cancelled).await.is_err() {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `fx::check` and `fx::generate` take the payload as the engine delivers it, and a request
    /// that does not decode is `FX_BAD_REQUEST` with no stacktrace.
    #[test]
    fn the_requests_decode_with_the_engine_caller_field() {
        let caller = crate::request::ENGINE_CALLER_FIELD;
        let check: CheckRequest =
            decode_request(FUNCTION_ID, json!({ "path": "./state", caller: "w" })).unwrap();
        assert_eq!(check.path, "./state");
        let generate: generate::GenerateRequest = decode_request(
            generate::FUNCTION_ID,
            json!({ "target": "rust", caller: "w" }),
        )
        .unwrap();
        assert_eq!(generate.target, "rust");

        let bad = [
            (
                FUNCTION_ID,
                decode_request::<CheckRequest>(
                    FUNCTION_ID,
                    json!({ "verify": "maybe", caller: "w" }),
                )
                .map(drop),
            ),
            (
                generate::FUNCTION_ID,
                decode_request::<generate::GenerateRequest>(
                    generate::FUNCTION_ID,
                    json!({ "verify": "maybe", caller: "w" }),
                )
                .map(drop),
            ),
        ];
        for (function_id, result) in bad {
            match result {
                Err(iii_sdk::Error::Remote {
                    code,
                    message,
                    stacktrace,
                    ..
                }) => {
                    assert_eq!(code, "FX_BAD_REQUEST");
                    assert!(
                        message
                            .starts_with(&format!("the request of {function_id} is not valid: ")),
                        "{message}"
                    );
                    assert_eq!(stacktrace, None);
                }
                other => panic!("{function_id}: {other:?}"),
            }
        }
    }

    /// A panic ends the wait with an error, and a client that goes ends the work.
    #[tokio::test]
    async fn the_thread_of_a_check_ends_with_its_work_or_its_client() {
        let client = iii_sdk::IIIClient::new("ws://127.0.0.1:1/ws");
        let operations = crate::operation::OperationManager::new(&client);
        let operation = operations.create(1).await;
        let task = on_own_thread(async { panic!("a test of a panic") });
        let error = joined(task, &operation).await.expect_err("a panic");
        assert_eq!(error.to_string(), "the check stopped: its thread ended");
        let status = operation.snapshot().await.status;
        assert_eq!(status, OperationStatus::Failed);

        // Also for a caller that reads the lines of the check.
        let operation = operations.create(1).await;
        let stderr = OutputStream::to_writer(tokio::io::sink());
        let mut report = CallerReport::start(stderr, CallerTerminal::default(), "a check").await;
        let task = Err(std::io::Error::other("no thread"));
        let followed = followed(&mut report, operation.subscribe(), task, &operation);
        let limit = std::time::Duration::from_secs(30);
        let ended = tokio::time::timeout(limit, followed).await.expect("an end");
        let error = ended.expect_err("no thread");
        assert_eq!(error.to_string(), "the check stopped: no thread");

        let (held, dropped) = oneshot::channel::<()>();
        let task = on_own_thread(async move {
            let _held = held;
            std::future::pending::<()>().await;
        });
        drop(task.expect("a thread"));
        dropped.await.expect_err("the work is dropped");
    }

    #[test]
    fn a_failed_write_leaves_no_temp_file() {
        let folder = tempfile::tempdir().expect("a temp folder");
        let file = folder.path().join(target::INTERFACE_FILE);
        std::fs::write(&file, "old\n").expect("write");
        // A part of the file is on the disk, then the disk is full.
        let full = |temp: &Path, text: &str| {
            std::fs::write(temp, &text[..2])?;
            Err(std::io::Error::other("no space left on device"))
        };
        assert!(write_new_with(&file, "new\n", full).is_err());
        let names: Vec<_> = std::fs::read_dir(folder.path())
            .expect("read")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from(target::INTERFACE_FILE)]
        );
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "old\n");
        // The same bytes: no write at all.
        assert!(!write_new_with(&file, "old\n", |_, _| unreachable!()).expect("same"));
        assert!(write_new(&file, "new\n").expect("written"));
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "new\n");
    }

    #[test]
    fn the_temp_file_has_a_short_name_beside_the_file() {
        let folder = tempfile::tempdir().expect("a temp folder");
        // A 251-byte name: the name and a UUID pass the 255-byte limit of a name.
        let file = folder.path().join(format!("{}.js", "a".repeat(248)));
        let mut temp = None;
        write_new_with(&file, "new\n", |path, text| {
            temp = Some(path.to_path_buf());
            std::fs::write(path, text)
        })
        .expect("written");
        let temp = temp.expect("a temp file");
        assert_eq!(temp.parent(), file.parent());
        let name = temp.file_name().expect("a name").to_string_lossy();
        assert!(name.starts_with(".iii-tmp-") && name.len() <= 45, "{name}");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "new\n");
    }
}
