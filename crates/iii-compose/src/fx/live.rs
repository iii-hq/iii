// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The live check: each worker of the run in its own VM, on the check's own
//! engine. The order is the demo's:
//!
//! ```text
//! read      the target, its run, its cases; the packages; the scan, the plan
//! stack     the engine with iii-calls-record, the adapter (with the image of
//!           each Rust worker); the boundary of the VMs, from its adapter::info
//!           and the host: a VM, or a jail on Linux without KVM (boundary.rs)
//! build     each path:// worker, the target with its coverage: Rust in the
//!           builder VM, the others on the host at the same time; the mocks.
//!           The servers of `fixtures` start meanwhile
//! peers     each `peer` of `fixtures`: its engine, its VM, and the worker in it
//! VMs       create each; upload (and worker-clients/ at /worker-clients), then
//!           install, all at once (network open)
//! start     one at a time, in the order of the run (network observed);
//!           the start step of the target at its turn
//! cases     run::one_run, over this Driver
//! cleanup   stop the VMs, the adapter, the engine (always: the stack's guard)
//! ```
//!
//! Each run of `cases.json` goes through these steps from `stack` on, but for the build, which
//! the first one does for all. After the last one, `run::conclude` gives the result.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use iii_fx_coverage::{Tool, shims::NO_COUNTS};
use iii_sandbox_contract::{
    ConfigReference, NetworkMode, config_references, referenced_names, shown_config_names,
    shown_config_path,
};
use indexmap::IndexMap;
use serde_json::{Value, json};

use super::boundary::{self, Boundary, Chosen, HostProbe, SandboxChoice};
use super::build::{self, Built, Host, Kind, ProjectLibrary, Request};
use super::builder::{self, Job};
use super::call_faults;
use super::call_faults::relay::{GO_ON, Relay, Stopped};
use super::call_faults::settle::{LIMITS, settle};
use super::caller::{Connection, Observers, Through};
use super::clients::{self, Alias, Library};
use super::env;
use super::error::FxError;
use super::faults::program::{self, LATE, Program, Supervisor};
use super::faults::{self, Change, Faults, Happened, NOT_AT_THE_END, WAIT_MAX_MS};
use super::fixtures::{self, Fixture, Running};
use super::gate::{Gate, Payload};
use super::hide::Hidden;
use super::json::{Json, Obj, py_str};
use super::judge::Ran as RanLines;
use super::list::Checked;
use super::loopback;
use super::mocks::{Destination, FunctionMocks, Mocks, file_mocks};
use super::npm_lock::LibraryPlaces;
use super::observe::{self, Observe};
use super::own;
use super::peer;
use super::placed::Placed;
use super::places::{Given, over};
use super::refusals::Refusals;
use super::report::Progress;
use super::run::{
    self, CallFrom, Case, DbSeen, Driver, FileChange, Flow, NO_ANSWER, OwnConnection,
    Run as CaseRun, RunError, Second, SlowCase, Started, Step, TOO_LARGE, publication_detail,
    recorded_identity,
};
use super::runs::add_text;
use super::source::{links_not_uploaded, not_uploaded, unlisted};
use super::stack::{
    self, CLIENT_NAME, CallParts, CallsReader, IMAGES, Options, RecordedCall, SHORT, Sandbox,
    Stack, WORKER_UP, calls_of, set_mocks,
};
use super::take::Answers;
use super::target::{self, BINARY_IMAGE, FIRST_RUN, Member, Run, Target};
use super::vm::{Measure, STATE, Size, Vm};
use crate::spawn::INTERFACE_ENV;
use crate::vm_call::{WORKER_CLIENTS_DIR, WORKER_CLIENTS_GUEST_PATH};

/// The env var with the `HOME` of the adapter: where it keeps its images.
/// Default: the daemon's own.
pub const SANDBOX_HOME_ENV: &str = "III_FX_SANDBOX_HOME";

/// One case call: the time that a caller of the engine waits when it says no other one.
const CALL: Duration = Duration::from_secs(30);
/// After the start of a worker, as the demo.
pub(super) const SETTLE: Duration = Duration::from_millis(600);
/// The most time that a worker with no connection has to come back, at the end of the run.
const BACK: Duration = Duration::from_secs(5);
/// An observer runs after the call, and nobody waits for it.
const OBSERVER: Duration = Duration::from_millis(500);
/// After the answer of the case: the time for a `call` of `during` with `"wait": false`.
const AT_THE_END: Duration = Duration::from_millis(WAIT_MAX_MS);
/// How long the work of a function after its answer has, when no case comes any more.
const AFTER: Duration = Duration::from_secs(1);
/// The most time the copy of the logs of a failed check takes.
const SAVE_LOGS: Duration = Duration::from_secs(60);
const LOG_LINES: usize = 12;

/// Where the live check runs, beside the daemon's own settings.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// The `iii` binary of the engine. None: the running one.
    pub iii: Option<PathBuf>,
}

/// The temp folder of one check: `build/`, `coverage/`, `logs/`, and the
/// folder of its stack. A check that fails keeps `logs/`, which its error
/// names; any other end (success, cancel, panic) removes it all.
pub struct Scratch {
    dir: PathBuf,
    keep: bool,
}

impl Scratch {
    pub fn new() -> Result<Scratch, FxError> {
        let dir = std::env::temp_dir().join(format!("iii-fx-check-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("logs")).map_err(|error| FxError::EngineFailed {
            message: format!("cannot make {}: {error}", dir.display()),
            log: None,
        })?;
        Ok(Scratch { dir, keep: false })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn logs(&self) -> PathBuf {
        self.dir.join("logs")
    }

    pub fn failed(&mut self) {
        self.keep = true;
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let logs = std::fs::read_dir(self.logs()).is_ok_and(|mut logs| logs.next().is_some());
        if self.keep && logs {
            for part in ["build", "coverage"] {
                let _ = std::fs::remove_dir_all(self.dir.join(part));
            }
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// The check of the worker in `folder`, with the compose file that runs it.
pub async fn check(
    folder: &Path,
    compose: Option<&Path>,
    settings: &Settings,
    sandbox: SandboxChoice,
    progress: &Progress,
) -> Result<Checked, FxError> {
    let mut scratch = Scratch::new()?;
    let checked = check_in(folder, compose, settings, sandbox, progress, &scratch).await;
    if checked.is_err() {
        scratch.failed();
    }
    checked
}

async fn check_in(
    folder: &Path,
    compose: Option<&Path>,
    settings: &Settings,
    sandbox: SandboxChoice,
    progress: &Progress,
    scratch: &Scratch,
) -> Result<Checked, FxError> {
    progress.phase("reading the worker").await;
    let compose = compose.map(target::load_compose).transpose()?;
    let mut target = target::read_target(&folder.to_string_lossy(), folder, compose.as_ref())?;
    target.can_start()?;
    let host = Host::current()?;
    let cases = target.cases.each_run().flat_map(|run| &run.cases);
    let has_ops = cases.flat_map(|case| case.faults.ops()).next().is_some();
    let cache = crate::state::StateStore::package_cache()
        .map_err(|error| FxError::NoSandbox(format!("the package cache: {error}")))?;

    // The Linux build of each package worker.
    let mut binaries: HashMap<String, PathBuf> = HashMap::new();
    for member in target.packages() {
        progress.working(&member.name, "fetching its package").await;
        let binary = target::fetch_package(member, &cache).await?;
        progress.done(&member.name, "fetched").await;
        binaries.insert(member.name.clone(), binary);
    }
    let folders: HashMap<String, PathBuf> = binaries
        .iter()
        .filter_map(|(name, binary)| Some((name.clone(), binary.parent()?.to_path_buf())))
        .collect();

    progress.phase("reading the source").await;
    target.read_library(compose.as_ref());
    if let Some(library) = &target.library {
        clients::gate(library)?; // before a build reads it
    }
    let aliases = aliases(&target, &binaries)?;
    let interfaces = target.interfaces(&folders)?;
    let (files, unread) = target.files(&folders);
    let adapter = target.adapter_warning(compose.as_ref());
    let (target, mut plans) = tokio::task::spawn_blocking(move || {
        let reads = target.reads(&interfaces)?;
        let mut plans = target.plans(reads, &interfaces)?;
        plans[0].files = files;
        plans[0].warnings.extend(unread);
        plans[0].warnings.extend(adapter);
        Ok::<_, FxError>((target, plans))
    })
    .await
    .map_err(|error| FxError::bad(format!("the scan stopped: {error}")))??;

    // Which worker builds where: a Rust worker in the builder VM of its image.
    let library = target.library.as_ref().map(|library| ProjectLibrary {
        project: library.base.clone(),
        folder: library.folder.clone(),
    });
    let mut on_host = Vec::new();
    let mut jobs = Vec::new();
    for member in &target.members {
        if binaries.contains_key(&member.name) {
            continue;
        }
        let mut request = member_request(member, member.name == target.name)?;
        request.library = library.clone();
        let kind = build::plan(host, &request, scratch.dir()).map(|plan| plan.kind);
        let build_env = match kind {
            Ok(Kind::Rust) => env::build_env(std::env::vars_os()),
            Ok(Kind::Go) => env::go_env(std::env::vars_os()),
            _ => env::BuildEnv::default(),
        };
        for warning in build_env.warnings {
            if !plans[0].warnings.contains(&warning) {
                plans[0].warnings.push(warning);
            }
        }
        if kind == Ok(Kind::Rust) {
            let (job_host, dir) = (host, scratch.dir().to_path_buf());
            let job = tokio::task::spawn_blocking(move || Job::new(job_host, request, &dir))
                .await
                .map_err(|error| FxError::bad(format!("the build files stopped: {error}")))??;
            jobs.push(job);
        } else {
            on_host.push(request);
        }
    }
    let builders: BTreeMap<String, String> = builder::images(&jobs)
        .iter()
        .map(|image| (image.key(), image.reference()))
        .collect();
    let mut options = match &settings.iii {
        Some(iii) => Options::with_binary(iii),
        None => Options::new()?,
    };
    options.temp_root = scratch.dir().to_path_buf();
    options.engine_references = references(&target.members);

    // The workers are built once. Each run has a new engine, new VMs, new fixtures and new mocks:
    // no file and no row goes from one run to the next.
    let (mut chosen, mut bench) = (None::<Chosen>, None::<Bench>);
    let (mut program, mut archives) = (Program::default(), Archives::default());
    let (mut runs, mut warnings) = (Vec::new(), Vec::new());
    let each_run = target.cases.each_run();
    let of_all: Vec<Fixture> = each_run.flat_map(|run| run.fixtures.clone()).collect();
    for at in 0..plans.len() {
        let cases = target.cases.each_run().nth(at).unwrap_or(&target.cases);
        let all: Vec<&str> = target.members.iter().map(|one| one.name.as_str()).collect();
        let build = &target;
        let target = target.of_run(cases)?;
        let name = plans[at].run.clone();
        let written = plans[at].written;
        let is_clean = plans.get(at + 1).is_some_and(|next| next.written);
        if !name.is_empty() || written || is_clean {
            let what = match (written, is_clean) {
                (true, _) => ", with what its cases break",
                (_, true) => ", without what its cases break",
                _ => "",
            };
            let shown = if name.is_empty() { FIRST_RUN } else { &name };
            progress.phase(format!("the run `{shown}`{what}")).await;
        }
        let of_run = |error: FxError| match name.as_str() {
            "" => error,
            name => error.in_run(name),
        };
        let fixtures = &target.cases.fixtures;
        let mut images = builders.clone();
        images.extend(fixtures::images(fixtures));
        if target.cases.loopback
            || target
                .cases
                .cases
                .iter()
                .any(|case| case.faults.has_program())
        {
            let image = program::image();
            images.insert(image.key(), image.reference());
        }

        progress.phase("starting the engine of the check").await;
        let mut stack = Stack::start(&options).await.map_err(of_run)?;
        progress.phase("starting the sandbox").await;
        // Each run has the boundary of the first one.
        let asked = match chosen.as_ref().map(|chosen| chosen.boundary) {
            None => sandbox,
            Some(Boundary::Vm) => SandboxChoice::Vm,
            Some(Boundary::Jail) => SandboxChoice::Jail,
        };
        let sandbox = start_sandbox(&mut stack, &cache, images, asked).await;
        let can_run = |chosen: Chosen| {
            fixtures::run_in(chosen.boundary, &of_all)?;
            loopback::run_in(chosen.boundary, cases)?;
            if has_ops {
                faults::run_in(chosen.boundary, host.guest)?;
            }
            Ok(chosen)
        };
        let ready = match sandbox.and_then(can_run) {
            Ok(boundary) => {
                let boundary = chosen.get_or_insert(boundary);
                progress
                    .phase(format!(
                        "boundary: {} ({})",
                        boundary.boundary.as_str(),
                        boundary.why
                    ))
                    .await;
                let servers = Running::start(&stack, fixtures, progress);
                let started = match bench.take() {
                    Some(bench) => servers.await.map(|servers| (bench, servers)),
                    None => {
                        let built =
                            build_all(&stack, host, &on_host, &jobs, scratch.dir(), progress);
                        tokio::try_join!(built, servers).and_then(|(built, servers)| {
                            let plan = &mut plans[0];
                            let source = plan.source.clone().unwrap_or_default();
                            let folder = target.target().folder.clone().unwrap_or_default();
                            plan.faults =
                                build_faults(&target.name, &folder, &jobs, &built, &source)?;
                            plan.warnings.extend(build_warnings(build, &jobs, &built));
                            let bench = Bench::new(build, &binaries, built, &aliases)?;
                            Ok((bench, servers))
                        })
                    }
                };
                match started {
                    Ok((bench, servers)) => bench
                        .ready(&target, &scratch.dir().join("coverage"), at)
                        .await
                        .map(|(measure, mocks)| (bench, measure, mocks, servers)),
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        let (Bench { workers, coverage }, measure, mocks, servers) = match ready {
            Ok(ready) => ready,
            Err(error) => {
                save_logs(&stack, &[], &scratch.logs()).await;
                let error = noted(error, &scratch.logs());
                stack.close().await;
                return Err(of_run(error));
            }
        };
        // The workers that this run does not start wait for a run that does.
        let is_here = |worker: &Worker| target.members.iter().any(|one| one.name == worker.name);
        let (workers, away): (Vec<_>, Vec<_>) = workers.into_iter().partition(is_here);
        let mut live = Live::new(stack, &target, workers, measure, mocks, progress.clone());
        live.fixtures = servers;
        live.program = std::mem::take(&mut program);
        live.archives = std::mem::take(&mut archives);
        live.one_of_many = plans.len() > 1;
        let checked = match run::one_run(&plans[at], &mut live).await {
            Ok(one) => {
                runs.push(one);
                // The engine of the last run says what an engine hosts.
                match at + 1 == plans.len() {
                    true => run::conclude(std::mem::take(&mut runs), &mut live)
                        .await
                        .map(Some),
                    false => Ok(None),
                }
            }
            Err(error) => Err(error),
        };
        let checked = match checked {
            Ok(checked) => {
                let left_out = live.measure.take().map(|measure| measure.warnings);
                let unfilled = std::mem::take(&mut live.unfilled);
                let fixtures = live.fixtures.warnings();
                for text in unfilled
                    .into_iter()
                    .chain(left_out.unwrap_or_default())
                    .chain(fixtures)
                {
                    let text = live.answers.hidden().text(&text).into_owned();
                    // The run without what its cases break said it.
                    if !(written && warnings.contains(&text)) {
                        add_text(&mut warnings, text, &name);
                    }
                }
                Ok(checked)
            }
            Err(error) => {
                let peers = &live.fixtures.peers;
                let vms: Vec<&Vm> = live.vms.iter().chain(peers.vms()).collect();
                save_logs(&live.stack, &vms, &scratch.logs()).await;
                peers.save_logs(&scratch.logs());
                let hidden = live.answers.hidden();
                hide_logs(&scratch.logs(), hidden);
                let error = FxError::from(error).each_text(|text| hidden.log(text).into_owned());
                Err(of_run(noted(error, &scratch.logs())))
            }
        };
        live.stop().await;
        program = std::mem::take(&mut live.program);
        archives = std::mem::take(&mut live.archives);
        let mut workers = std::mem::take(&mut live.workers);
        workers.extend(away);
        workers.sort_by_key(|worker| all.iter().position(|name| *name == worker.name));
        bench = Some(Bench { workers, coverage });
        live.stack.close().await;
        if let Some(checked) = checked? {
            return Ok(finished(checked, warnings, chosen));
        }
    }
    Err(FxError::bad("the check has no run."))
}

/// `checked` with the warnings of its coverage snapshots and the boundary of its VMs.
fn finished(mut checked: Checked, left_out: Vec<String>, boundary: Option<Chosen>) -> Checked {
    checked.warnings.extend(left_out);
    checked.boundary = boundary;
    checked
}

/// The names of the `${NAME}` references in the `config_override` of the workers of the run:
/// those of each string alone, as the engine reads them.
fn references(members: &[Member]) -> BTreeSet<String> {
    members
        .iter()
        .flat_map(|member| references_in(&member.config))
        .flat_map(|reference| referenced_names(&reference.value))
        .collect()
}

/// The strings of a configuration that hold a reference. A worker of a check expands only the
/// ones of its `config_override`.
pub(super) fn references_in(config: &Json) -> Vec<ConfigReference> {
    serde_json::to_value(config)
        .map(|config| config_references(&config))
        .unwrap_or_default()
}

/// Why a worker of the run gets no configuration: each reference in `value`, its configuration,
/// that the engine of the check does not expand; where it is written; what to do. `cases`: the
/// ones in the `config` of `cases.json`, for the worker under test. `compose`: the ones that
/// expand. `has`: whether the engine has a variable.
fn unfilled(
    worker: &str,
    value: &Value,
    cases: &[ConfigReference],
    compose: &[ConfigReference],
    has: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut out = Vec::new();
    for reference in config_references(value) {
        let mut names = referenced_names(&reference.value);
        let (written, why, to_do) = if compose.contains(&reference) {
            names.retain(|name| reference.value.contains(&format!("${{{name}}}")) && !has(name));
            (
                "the `config_override` of the compose file",
                "the engine of the check has no value for it: the worker gets no configuration \
                 (EXPAND_FAILED)",
                "Set the variable in the environment of the daemon, or write `${NAME:default}` there.",
            )
        } else {
            let (written, to_do) = if cases.contains(&reference) {
                (
                    "the `config` of cases.json",
                    "Write a value there, or put the reference in the `config_override` of the \
                     compose file.",
                )
            } else {
                (
                    "a default of the worker",
                    "Give the key a value in the `config` of cases.json, or put the reference in \
                     the `config_override` of the compose file.",
                )
            };
            let why = "a check expands only a reference of the `config_override` of the compose \
                       file: the worker gets no configuration (FORBIDDEN)";
            (written, why, to_do)
        };
        if names.is_empty() {
            continue;
        }
        out.push(format!(
            "the configuration of `{worker}` has {} at `{}`, from {written}, and {why}. {to_do}",
            shown_config_names(&names),
            shown_config_path(&reference.path),
        ));
    }
    out
}

/// Whether the worker under test, measured with `tool`, writes the caches of Python.
fn is_python(tool: Option<Tool>) -> bool {
    tool == Some(Tool::CoveragePy)
}

/// The adapter of the check, with the images of its VMs: the presets, and
/// `custom_images`, the image of each Rust builder. Then the boundary of the
/// check, from its `adapter::info` and the host: each VM asks for it.
async fn start_sandbox(
    stack: &mut Stack,
    cache: &Path,
    custom_images: BTreeMap<String, String>,
    asked: SandboxChoice,
) -> Result<Chosen, FxError> {
    let binary = stack::adapter_binary(cache).await?;
    let mut sandbox = Sandbox::new(&binary);
    sandbox.home = std::env::var_os(SANDBOX_HOME_ENV)
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    sandbox.images = IMAGES.iter().map(|image| image.to_string()).collect();
    sandbox.custom_images = custom_images;
    let info = stack.start_sandbox(&sandbox).await?;
    let chosen = boundary::choose(asked, &HostProbe::current(), &info, &binary)?;
    stack.set_boundary(chosen.boundary);
    Ok(chosen)
}

/// What each path:// worker of the run built, by its name.
type BuiltWorkers = HashMap<String, Built>;

/// The builds of a check: the Rust workers in the builder VM, and the others
/// on the host at the same time.
async fn build_all(
    stack: &Stack,
    host: Host,
    on_host: &[Request],
    jobs: &[Job],
    temp: &Path,
    progress: &Progress,
) -> Result<BuiltWorkers, FxError> {
    progress.phase("building the workers").await;
    let host_builds = async {
        let mut out = Vec::new();
        for request in on_host {
            progress.working(&request.name, "building").await;
            match build::build(host, request, temp).await {
                Ok(built) => {
                    progress.done(&request.name, "built").await;
                    out.push((request.name.clone(), built));
                }
                Err(error) => {
                    progress.failed(&request.name, "the build failed").await;
                    return Err(FxError::from(error));
                }
            }
        }
        Ok(out)
    };
    let rust_builds = builder::build_rust(stack, host, jobs, temp, progress);
    let (host_built, rust_built) = tokio::try_join!(host_builds, rust_builds)?;
    let names = jobs.iter().map(|job| job.request.name.clone());
    Ok(host_built
        .into_iter()
        .chain(names.zip(rust_built))
        .collect())
}

/// The ERRORs of the build of the target `name`: a link that the upload leaves out. For a Rust
/// worker of `jobs`: it names a file that the upload leaves out, or it read a file of the
/// project that `source`, the one of its interface, does not have.
fn build_faults(
    name: &str,
    folder: &Path,
    jobs: &[Job],
    built: &BuiltWorkers,
    source: &Obj,
) -> Result<Vec<String>, FxError> {
    let Some(built) = built.get(name) else {
        return Ok(Vec::new()); // a package
    };
    let Some(job) = jobs.iter().find(|job| job.request.name == name) else {
        let errors = built.refused.iter().filter(|one| one.error);
        return Ok(links_not_uploaded(folder, errors).into_iter().collect());
    };
    let faults = [
        not_uploaded(folder, &job.refused),
        unlisted(folder, &built.reads, source, &job.refused)?,
    ];
    Ok(faults.into_iter().flatten().collect())
}

/// The versions of async-trait that the build of `job` does not know and whose methods have
/// no count, for a worker with such methods in its code. `log`: the one of its build.
fn no_counts(job: &Job, log: &str) -> Option<String> {
    let versions = log.lines().filter_map(|line| line.strip_prefix(NO_COUNTS));
    let versions = versions.filter_map(|version| semver::Version::parse(version.trim()).ok());
    let versions = versions.collect::<BTreeSet<_>>().into_iter();
    let version = versions.map(|version| version.to_string());
    let version = version.collect::<Vec<_>>().join(", ");
    if version.is_empty() {
        return None;
    }
    let uses = |file: &PathBuf| {
        file.extension().is_some_and(|end| end == "rs")
            && std::fs::read_to_string(file).is_ok_and(|text| text.contains("async_trait"))
    };
    job.closure.iter().any(uses).then(|| {
        format!(
            "this version of async-trait ({version}) gives no counts: the check does not know \
             its source, so each line of a method of `#[async_trait]` counts as a line that no \
             case ran, and a function that reaches one is at most `declared`. Use the published \
             0.1.92 (`cargo update -p async-trait --precise 0.1.92`)."
        )
    })
}

/// An async-trait without counts, and the links and the files that the upload of each other
/// worker of the run leaves out.
fn build_warnings(target: &Target, jobs: &[Job], built: &BuiltWorkers) -> Vec<String> {
    let own = jobs.iter().find(|job| job.request.name == target.name);
    let no_counts = own.and_then(|job| {
        let log = std::fs::read(&built.get(&target.name)?.log).ok()?;
        no_counts(job, &String::from_utf8_lossy(&log))
    });
    let others = target.members.iter().filter(|one| one.name != target.name);
    let texts = others.filter_map(|member| {
        let (name, folder) = (&member.name, member.folder.as_ref()?);
        let text = match jobs.iter().find(|job| job.request.name == *name) {
            Some(job) => not_uploaded(folder, &job.refused),
            None => {
                let refused = &built.get(name)?.refused;
                links_not_uploaded(folder, refused.iter().filter(|one| one.error))
            }
        };
        Some(format!("`{name}`, a worker of the run: {}", text?))
    });
    no_counts.into_iter().chain(texts).collect()
}

/// What each run of the check has from the one before: the workers of the run in their order, as
/// they were built, and what the read of the coverage of the target needs.
struct Bench {
    workers: Vec<Worker>,
    coverage: Option<build::Coverage>,
}

impl Bench {
    fn new(
        target: &Target,
        binaries: &HashMap<String, PathBuf>,
        mut built: BuiltWorkers,
        aliases: &HashMap<String, Alias>,
    ) -> Result<Bench, FxError> {
        let mut workers = Vec::new();
        let mut coverage = None;
        for member in &target.members {
            let worker = match binaries.get(&member.name) {
                Some(binary) => Worker::package(member, binary)?,
                None => {
                    let built = built
                        .remove(&member.name)
                        .ok_or_else(|| FxError::bad(format!("`{}` has no build.", member.name)))?;
                    if member.name == target.name {
                        coverage = built.coverage.clone();
                    }
                    let alias = aliases.get(&member.name).cloned();
                    Worker::built(member, built, target.library.as_ref(), alias)?
                }
            };
            workers.push(worker);
        }
        Ok(Bench { workers, coverage })
    }

    /// The coverage of the target in the run `at`, with a folder of its own in `raw`, and the
    /// listeners of its mocks.
    async fn ready(
        &self,
        target: &Target,
        raw: &Path,
        at: usize,
    ) -> Result<(Option<Measure>, Mocks), FxError> {
        let mocks = Mocks::start(target.cases.destinations.clone())
            .await
            .map_err(|error| FxError::EngineFailed {
                message: format!("the listeners of the mocks: {error}"),
                log: None,
            })?
            .with_run(target.cases.mocks.clone());
        let measure = match &self.coverage {
            Some(coverage) => Some(Measure::new(coverage, &raw.join(at.to_string())).await?),
            None => None,
        };
        Ok((measure, mocks))
    }
}

/// The end of each worker's log, and the logs of the engine and of the
/// adapter, in `logs`: the stack removes its own folder.
async fn save_logs(stack: &Stack, vms: &[&Vm], logs: &Path) {
    let save = async {
        for vm in vms {
            let tail = vm
                .exec(
                    stack,
                    &format!("tail -n 200 {STATE}/worker.log"),
                    Duration::from_secs(15),
                )
                .await
                .map(|done| done.output())
                .unwrap_or_else(|error| error.to_string());
            let _ = std::fs::write(logs.join(format!("worker-{}.log", vm.name)), tail);
        }
    };
    let _ = tokio::time::timeout(SAVE_LOGS, save).await;
    for (from, name) in [
        (stack.engine_log(), "engine.log"),
        (stack.adapter_log(), "adapter.log"),
    ] {
        if let Ok(bytes) = std::fs::read(from) {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let _ = std::fs::write(logs.join(name), stack.hide(text));
        }
    }
}

/// A worker can log a value that a case took.
fn hide_logs(logs: &Path, hidden: &Hidden) {
    for entry in std::fs::read_dir(logs).into_iter().flatten().flatten() {
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        if let Cow::Owned(text) = hidden.log(&String::from_utf8_lossy(&bytes)) {
            let _ = std::fs::write(entry.path(), text);
        }
    }
}

/// The build of a path:// worker: the target with its coverage.
fn member_request(member: &Member, is_target: bool) -> Result<Request, FxError> {
    let folder = member
        .folder
        .clone()
        .ok_or_else(|| FxError::bad(format!("`{}` has no folder.", member.name)))?;
    build_request(&member.name, folder, is_target)
}

/// The build of the worker in `folder`, as its `iii.worker.yaml` says: with
/// `build.features` and `build.tags`. `coverage`: the worker under test.
pub fn build_request(
    name: &str,
    folder: PathBuf,
    coverage: bool,
) -> Result<build::Request, FxError> {
    let manifest = target::read_manifest(&folder)?.unwrap_or_default();
    Ok(build::Request {
        name: name.to_string(),
        folder,
        language: manifest.language,
        deploy: manifest.deploy,
        bin: manifest.bin,
        coverage,
        features: manifest.build.features,
        tags: manifest.build.tags,
        library: None,
    })
}

/// The alias of each npm worker of the run that is built from its folder
/// ([`clients::alias_of`]). A refused alias stops the check here, before the
/// builds and the VMs.
fn aliases(
    target: &Target,
    packages: &HashMap<String, PathBuf>,
) -> Result<HashMap<String, Alias>, FxError> {
    let mut out = HashMap::new();
    let Some(library) = &target.library else {
        return Ok(out);
    };
    for member in &target.members {
        let Some(folder) = member.folder.as_ref() else {
            continue;
        };
        if packages.contains_key(&member.name) {
            continue;
        }
        if let Some(alias) =
            clients::alias_of(library, &member.name, folder, member.run.language())?
        {
            out.insert(member.name.clone(), alias);
        }
    }
    Ok(out)
}

/// A worker of the run, ready for its VM.
struct Worker {
    name: String,
    image: String,
    /// Each file and its name in `/work`.
    files: Vec<(PathBuf, String)>,
    /// What may go to its VM: each one of `files`.
    gate: Gate,
    /// The links that `files` does not have, for the message of a failed install.
    left_out: Option<String>,
    /// Why its VM does not have the `iii.worker.yaml` that the host has, for the message of a worker
    /// that is not up: the SDK of Go stops with no manifest.
    no_manifest: Option<String>,
    /// Where its VM has the library (see [`clients::guest_place`]).
    library: String,
    /// The second place of a linked library (see [`clients::alias_of`]).
    alias: Option<Alias>,
    /// The folders of the library on the host, for the lock of npm.
    places: LibraryPlaces,
    install: String,
    start: String,
    environment: IndexMap<String, String>,
    config: Json,
}

impl Worker {
    fn package(member: &Member, binary: &Path) -> Result<Worker, FxError> {
        let name = binary
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let folder = binary.parent().unwrap_or(binary);
        let refused = |why: String| not_used(member, binary, &why);
        let mut gate = Gate::of(folder).map_err(|error| refused(error.to_string()))?;
        gate.pass_own(folder, binary).map_err(refused)?;
        let mut files = vec![(binary.to_path_buf(), name.clone())];
        // The program can be in a folder of the package.
        let root = crate::registry::package_root(binary).unwrap_or(folder);
        let mut no_manifest = None;
        if let Some(manifest) = nearest_manifest(folder, root) {
            match gate.pass_own(root, &manifest) {
                Ok(()) => files.push((manifest, target::MANIFEST_FILE.to_string())),
                Err(why) => no_manifest = Some(not_used_text(member, &manifest, &why)),
            }
        }
        Ok(Worker {
            name: member.name.clone(),
            image: BINARY_IMAGE.to_string(),
            files,
            gate,
            left_out: None,
            no_manifest,
            library: WORKER_CLIENTS_GUEST_PATH.to_string(),
            alias: None,
            places: LibraryPlaces::default(),
            install: String::new(),
            start: format!("./{name}"),
            environment: member.environment.clone(),
            config: member.config.clone(),
        })
    }

    /// A built worker. A file of the library in its folder (a worker in the
    /// compose folder) is not its own: the VM gets it with the library.
    fn built(
        member: &Member,
        built: Built,
        library: Option<&Library>,
        alias: Option<Alias>,
    ) -> Result<Worker, FxError> {
        let mut gate = built.gate;
        let mut files: Vec<(PathBuf, String)> = built
            .files
            .iter()
            .filter(|file| !library.is_some_and(|library| clients::holds(library, file)))
            .map(|file| {
                let name = file.strip_prefix(&built.root).unwrap_or(file);
                (file.clone(), name.to_string_lossy().into_owned())
            })
            .collect();
        // Beside its program, as a package has it: its SDK reads it.
        if let Some(interface) = &member.interface {
            gate.pass_named(interface)
                .map_err(|why| not_used(member, interface, &why))?;
            files.push((interface.clone(), target::INTERFACE_FILE.to_string()));
        }
        // The SDK of Go reads the name of the worker there at its start. The one of Rust has it
        // from the build, and the files of a source worker have it. A program with an id for each
        // function does not read it: with one that the gate refuses, the check goes on.
        let mut no_manifest = None;
        let manifest = member.folder.as_ref().and_then(|folder| match built.kind {
            Kind::Go => nearest_manifest(folder, folder),
            Kind::Binary => {
                // The SDK takes the real place of the program.
                let real = built.binary.as_ref()?.canonicalize().ok()?;
                let from = real.parent().filter(|from| from.starts_with(folder));
                nearest_manifest(from.unwrap_or(folder), folder)
            }
            _ => None,
        });
        if let Some(manifest) = manifest {
            match gate.pass_named(&manifest) {
                Ok(()) => files.push((manifest, target::MANIFEST_FILE.to_string())),
                Err(why) => no_manifest = Some(not_used_text(member, &manifest, &why)),
            }
        }
        let (install, start) = match &member.run {
            Run::Source { install, start, .. } => (install.clone(), start.clone()),
            Run::Build { start, .. } | Run::Binary { start, .. } => (String::new(), start.clone()),
            Run::Package { .. } => (String::new(), String::new()),
        };
        let mut places = LibraryPlaces::default();
        let library = match (library, &member.folder) {
            (Some(library), Some(folder)) => {
                let place = clients::guest_place(library, folder);
                let clients = library.base.join(WORKER_CLIENTS_DIR);
                places.worker.clone_from(folder);
                places.library.push((clients, place.clone()));
                // npm saves the target of a link, also when it has no place of its own in the VM.
                let target = alias.as_ref().map_or(&place, |alias| &alias.place);
                let target = (library.folder.clone(), target.clone());
                places.library.push(target);
                place
            }
            _ => WORKER_CLIENTS_GUEST_PATH.to_string(),
        };
        // A Rust worker runs in the image of its build.
        let image = built
            .image
            .unwrap_or_else(|| member.run.image().to_string());
        Ok(Worker {
            name: member.name.clone(),
            image,
            files,
            left_out: links_not_uploaded(gate.folder(), &built.refused),
            no_manifest,
            gate,
            library,
            alias,
            places,
            install,
            start,
            environment: member.environment.clone(),
            config: member.config.clone(),
        })
    }
}

/// A file of `member` that the gate refuses.
fn not_used(member: &Member, file: &Path, why: &str) -> FxError {
    FxError::bad(not_used_text(member, file, why))
}

/// The `iii.worker.yaml` that the SDK of Go reads for a program in `folder`: the nearest one, up to
/// the folder `top`.
fn nearest_manifest(folder: &Path, top: &Path) -> Option<PathBuf> {
    let folders = folder.ancestors().take_while(|at| at.starts_with(top));
    let mut manifests = folders.map(|at| at.join(target::MANIFEST_FILE));
    manifests.find(|manifest| manifest.is_file())
}

fn not_used_text(member: &Member, file: &Path, why: &str) -> String {
    let (name, file) = (&member.name, file.display());
    format!("the check does not use {file} of `{name}`: {why}.")
}

/// The files of the library as one tar.gz, for each VM.
async fn library_archive(library: Library) -> Result<Payload, FxError> {
    tokio::task::spawn_blocking(move || {
        let (gate, files) = clients::files(&library)?;
        gate.pack(&files).map_err(|error| {
            let folder = library.folder.display();
            FxError::bad(format!("the files of {folder}: {error}"))
        })
    })
    .await
    .map_err(|error| FxError::bad(format!("the archive stopped: {error}")))?
}

/// The message of a worker that is not up, with the manifests that the VMs do not have.
fn with_manifests<'a>(message: String, workers: impl IntoIterator<Item = &'a Worker>) -> String {
    let texts = workers
        .into_iter()
        .filter_map(|worker| worker.no_manifest.as_deref());
    texts.fold(message, |message, text| {
        format!("{message} No manifest: {text}")
    })
}

/// The error of a failed install, with the links that the VM does not have.
fn with_links(mut error: FxError, left_out: Option<&str>) -> FxError {
    if let (FxError::BuildFailed { message, .. }, Some(links)) = (&mut error, left_out) {
        *message = format!("{message} {links}");
    }
    error
}

/// The env of a worker's start: the check's engine and the worker's name, then
/// what compose gives. The target gets what its cases give, the env of its
/// coverage tool, and last `III_INTERFACE` empty: its SDK reads no
/// `interface.json`, so the schemas and the effects that it registers are the
/// ones of its code, and not the ones of the last check.
fn start_env(
    url: String,
    worker: &Worker,
    target: Option<(&Given, Vec<(String, String)>)>,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = vec![
        ("III_URL".into(), url),
        ("III_WORKER_NAME".into(), worker.name.clone()),
    ];
    env.extend(worker.environment.clone());
    if let Some((test, measure)) = target {
        if let Some(given) = test.env.as_obj() {
            env.extend(
                given
                    .iter()
                    .map(|(key, value)| (key.clone(), py_str(value))),
            );
        }
        env.extend(measure);
        env.push((INTERFACE_ENV.into(), String::new()));
    }
    env
}

/// The live [`Driver`].
pub struct Live {
    stack: Stack,
    target: String,
    at: usize,
    workers: Vec<Worker>,
    vms: Vec<Vm>,
    measure: Option<Measure>,
    mocks: Mocks,
    fixtures: Running,
    calls: CallsReader,
    /// Calls read and not yet given to a step.
    pending: Vec<RecordedCall>,
    function_mocks: FunctionMocks,
    /// What the cases take from the answers of earlier ones.
    answers: Answers,
    /// The observers of the check, from before the start step ends.
    observe: Vec<Observe>,
    /// A case comes from an observer.
    from_observers: bool,
    /// What makes the observers of these cases, when there is one.
    observers: Option<Observers>,
    /// What makes the faults of the cases, built one time.
    program: Program,
    /// The operations of the worker that a case names, and [`program::LOOPBACK`].
    ops: BTreeSet<String>,
    /// A case has a fault, or changes files, or the loopback is up.
    has_faults: bool,
    /// The one that runs, when `ops` has something.
    supervisor: Option<Arc<Supervisor>>,
    /// A case makes a call of the worker fail or wait.
    has_relay: bool,
    /// The peers that need one too.
    relayed: BTreeSet<Destination>,
    /// What the worker under test dials then, in place of the engine.
    relay: Option<Relay>,
    /// The function ids of the cases: the target is up when it has them.
    case_ids: Vec<String>,
    /// The functions that a step of `during` calls.
    called: BTreeSet<String>,
    /// The connections of their own, each with its case.
    connections: Vec<(String, OwnConnection)>,
    test: Given,
    /// The `files` of the run.
    files: Vec<Placed>,
    progress: Progress,
    runs: usize,
    /// The library `worker-clients` of the project: each VM gets it.
    library: Option<Library>,
    /// The names that the engine gets for the compose file ([`references`]).
    references: BTreeSet<String>,
    /// Why a worker of the run gets no configuration ([`unfilled`]).
    unfilled: Vec<String>,
    /// See [`Driver::lines_left`].
    lines_left: Option<RanLines>,
    /// The check has more runs than this one.
    one_of_many: bool,
    archives: Archives,
}

/// The archives for the VMs. They are of the first run: each run tests the same files, also when
/// somebody changes one between two runs.
#[derive(Default)]
struct Archives {
    /// By the name of the worker.
    workers: BTreeMap<String, Payload>,
    library: Option<Payload>,
}

impl Live {
    fn new(
        stack: Stack,
        target: &Target,
        workers: Vec<Worker>,
        measure: Option<Measure>,
        mocks: Mocks,
        progress: Progress,
    ) -> Live {
        let at = workers
            .iter()
            .position(|worker| worker.name == target.name)
            .unwrap_or_default();
        let mut case_ids: Vec<String> = Vec::new();
        let mut called = BTreeSet::new();
        let mut connections = Vec::new();
        for case in &target.cases.cases {
            called.extend(case.faults.called().map(str::to_string));
            if let Some(CallFrom::Own(own)) = &case.caller {
                connections.push((case.name.clone(), own.clone()));
            }
            if !case_ids.contains(&case.function) {
                case_ids.push(case.function.clone());
            }
        }
        let faults = || target.cases.cases.iter().map(|case| &case.faults);
        let loopback = target.cases.loopback;
        let ops = faults().flat_map(Faults::ops);
        Live {
            stack,
            target: target.name.clone(),
            at,
            workers,
            vms: Vec::new(),
            measure,
            mocks,
            fixtures: Running::default(),
            calls: CallsReader::new(),
            pending: Vec::new(),
            function_mocks: FunctionMocks::default(),
            answers: Answers::new(&target.cases.cases),
            observe: target.cases.observe.clone(),
            from_observers: (target.cases.cases.iter())
                .any(|case| case.caller == Some(CallFrom::Observer)),
            observers: None,
            program: Program::default(),
            ops: ops
                .chain(loopback.then_some(program::LOOPBACK))
                .map(String::from)
                .collect(),
            has_faults: loopback || faults().any(Faults::has_program),
            supervisor: None,
            has_relay: faults().any(Faults::has_relay),
            relayed: faults()
                .flat_map(Faults::peers)
                .map(|(_, at)| at.clone())
                .collect(),
            relay: None,
            case_ids,
            called,
            connections,
            test: target.cases.test.clone(),
            files: target.cases.files.clone(),
            progress,
            runs: 0,
            library: target.library.clone(),
            references: references(&target.members),
            unfilled: Vec::new(),
            lines_left: None,
            one_of_many: false,
            archives: Archives::default(),
        }
    }

    async fn start_all(&mut self) -> Result<Started, FxError> {
        let stack = &self.stack;
        let progress = &self.progress;
        let events = (!self.observe.is_empty()).then(|| observe::take_events(stack.client()));
        if self.from_observers {
            self.observers = Some(Observers::new(stack.client()));
        }

        progress.phase("starting the VMs").await;
        for worker in &self.workers {
            progress.working(&worker.name, "starting its VM").await;
            let vm = Vm::create(stack, &worker.name, &worker.image, Size::WORKER).await?;
            vm.check_tools(stack, &worker.image).await?;
            self.vms.push(vm);
        }

        progress.phase("putting the workers in their VMs").await;
        let mut archives = Vec::new();
        for worker in &self.workers {
            if let Some(archive) = self.archives.workers.get(&worker.name) {
                archives.push(archive.clone());
                continue;
            }
            let (gate, files) = (worker.gate.clone(), worker.files.clone());
            let places = worker.places.clone();
            let archive = tokio::task::spawn_blocking(move || gate.pack_worker(&files, &places))
                .await
                .map_err(|error| FxError::bad(format!("the archive stopped: {error}")))?
                .map_err(|error| {
                    FxError::bad(format!("the files of `{}`: {error}", worker.name))
                })?;
            if self.one_of_many {
                let name = worker.name.clone();
                self.archives.workers.insert(name, archive.clone());
            }
            archives.push(archive);
        }
        let library = match (&self.archives.library, &self.library) {
            (Some(archive), _) => Some(archive.clone()),
            (None, Some(library)) => Some(library_archive(library.clone()).await?),
            (None, None) => None,
        };
        if self.one_of_many {
            self.archives.library = library.clone();
        }
        let worker = &self.workers[self.at];
        let of_peer = (!self.fixtures.peers.is_empty()).then(|| peer::server::Build {
            worker: &worker.name,
            image: &worker.image,
            files: archives[self.at].clone(),
            library: library
                .clone()
                .map(|files| (files, worker.library.as_str(), worker.alias.as_ref())),
            install: &worker.install,
            start: &worker.start,
        });
        let uploads = self.vms.iter_mut().zip(archives).zip(&self.workers);
        futures::future::try_join_all(uploads.map(|((vm, bytes), worker)| {
            let library = library.clone();
            async move {
                vm.upload(stack, bytes).await?;
                if let Some(library) = library {
                    vm.upload_library(stack, library, &worker.library, worker.alias.as_ref())
                        .await?;
                }
                Ok::<_, FxError>(())
            }
        }))
        .await?;
        let target = &self.vms[self.at];
        target.prepare_disk(stack).await?;
        if let Some(measure) = &self.measure {
            measure.prepare(target, stack).await?;
        }

        let mut processes = Vec::new();
        if self.has_faults {
            // Before the install, whose code is of the worker and of its dependencies.
            processes = Program::processes(stack, &self.vms[self.at]).await?;
            self.program.build(stack).await?;
        }
        progress.phase("installing, with the network open").await;
        let measure = self.measure.as_ref();
        let at = self.at;
        let vms = self.vms.iter().zip(&self.workers).enumerate();
        let installs = futures::future::try_join_all(vms.map(|(index, (vm, worker))| async move {
            vm.policy(stack, NetworkMode::Allow, Vec::new(), Vec::new())
                .await?;
            progress.working(&worker.name, "installing").await;
            let installed = vm.install(stack, &worker.install).await;
            installed.map_err(|error| with_links(error, worker.left_out.as_deref()))?;
            if index == at
                && let Some(measure) = measure
            {
                measure.install(vm, stack).await?;
            }
            // A done row: the time of "ready" counts from the start.
            progress.done(&worker.name, "installed").await;
            Ok::<_, FxError>(())
        }));
        // Up before the worker under test, which can dial it at its start.
        let peers = async {
            let Some(build) = &of_peer else {
                return Ok(());
            };
            let started = self.fixtures.peers.start(stack, build, progress).await;
            started.map_err(|error| with_links(error, worker.left_out.as_deref()))
        };
        tokio::try_join!(installs, peers)?;
        if self.has_faults {
            let supervisor = self
                .program
                .put(stack, &self.vms[self.at], &processes)
                .await?;
            // With only `before`, the worker starts as in each other check.
            self.supervisor = (!self.ops.is_empty()).then(|| Arc::new(supervisor));
        }
        // What the install and the check did is not the worker's.
        let target = &mut self.vms[self.at];
        target.put_files(stack, &self.files).await?;
        target.flows(stack, Duration::ZERO).await?;
        target.files(stack).await?;
        if is_python(self.measure.as_ref().map(|measure| measure.tool)) {
            target.leave_out_python_caches(stack).await?;
        }

        progress
            .phase("starting the workers: from here each connection is recorded")
            .await;
        // The mocks of the run answer the first call of the first worker.
        self.function_mocks = self.mocks.function_mocks();
        set_mocks(stack.client(), &self.function_mocks).await?;
        self.fixtures.peers.open(&self.mocks).await?;
        if self.has_relay {
            let bad = |error: std::io::Error| FxError::EngineFailed {
                message: format!("a relay to an engine of the check did not start: {error}."),
                log: None,
            };
            let relay = Relay::start(stack.guest_port()).await.map_err(bad)?;
            let peers = &mut self.fixtures.peers;
            peers.relay(&relay, &self.relayed).await.map_err(bad)?;
            self.vms[self.at].dials = Some(relay.port);
            self.relay = Some(relay);
        }
        // Each worker has its token before the code of any one runs: none can take the name
        // of a later one.
        let mut starts = Vec::new();
        for (index, worker) in self.workers.iter().enumerate() {
            let is_target = index == self.at;
            let measure = match (&self.measure, is_target) {
                (Some(measure), true) => measure.env(),
                _ => Vec::new(),
            };
            let target = is_target.then_some((&self.test, measure));
            let vm = &self.vms[index];
            let env = start_env(vm.engine_url(vm.engine_port(stack)), worker, target);
            let mut config = worker.config.clone();
            if is_target {
                config = over(&config, &self.test.config);
            }
            let entry = env
                .iter()
                .rev()
                .find(|(key, _)| key == "III_CONFIG_NAME")
                .map_or_else(|| worker.name.clone(), |(_, value)| value.clone());
            let config = config
                .truthy()
                .then(|| serde_json::to_value(&config).unwrap_or(Value::Null));
            let references = references_in(&worker.config);
            let token = stack.arm(&worker.name, &entry, references).await?;
            if is_target {
                self.fixtures.peers.admit(&token).await?;
            }
            starts.push((env, entry, config, token));
        }
        let mut started = None;
        for (index, (env, entry, config, token)) in starts.into_iter().enumerate() {
            let worker = &self.workers[index];
            let is_target = index == self.at;
            let vm = &self.vms[index];
            progress.working(&worker.name, "starting").await;
            // Only the worker under test reaches the servers of `fixtures`.
            let forwards = if is_target {
                self.fixtures.forwards()
            } else {
                Vec::new()
            };
            let port = vm.engine_port(stack);
            vm.policy(stack, NetworkMode::Observe, vec![port], forwards)
                .await?;
            if let Some(value) = config {
                // As compose does before it starts a container.
                stack
                    .call(
                        "configuration::set",
                        json!({ "id": entry, "value": value, "flush": false }),
                        SHORT,
                    )
                    .await
                    .map_err(|error| FxError::EngineFailed {
                        message: format!(
                            "cannot give the configuration of `{}` to the engine: {error}",
                            worker.name
                        ),
                        log: None,
                    })?;
            }
            if is_target && !self.ops.is_empty() {
                let ops = self.ops.iter().map(String::as_str);
                let start = program::under(ops, &worker.start);
                vm.start(stack, &env, &token, &start).await?;
                if let Some(supervisor) = &self.supervisor {
                    supervisor.up(stack, vm).await?;
                    if self.ops.contains(program::LOOPBACK) {
                        self.vms[index].loopback = Some(supervisor.clone());
                    }
                }
            } else {
                vm.start(stack, &env, &token, &worker.start).await?;
            }
            let vm = &self.vms[index];

            let name = worker.name.clone();
            let later: Vec<&str> = self.workers[index + 1..]
                .iter()
                .map(|worker| worker.name.as_str())
                .collect();
            let case_ids = cases_at_its_turn(&self.case_ids, &later);
            // Each case function is of a later worker: the target is up with one of its own.
            let any = case_ids.is_empty() && !self.case_ids.is_empty();
            let up = self
                .calls
                .wait_up(stack.client(), &name, WORKER_UP, |reader| {
                    if is_target && !any {
                        reader.has_all(case_ids.iter().map(String::as_str))
                    } else {
                        reader.has_any_of(&name)
                    }
                })
                .await;
            // Its default can be in the configuration only now.
            let asked = json!({ "id": entry, "raw": true });
            if let Ok(stored) = stack.call("configuration::get", asked, SHORT).await {
                let cases = is_target.then(|| references_in(&self.test.config));
                self.unfilled.extend(unfilled(
                    &name,
                    &stored["value"],
                    &cases.unwrap_or_default(),
                    &references_in(&worker.config),
                    |name| {
                        env::is_for_engine(name, &self.references)
                            && std::env::var_os(name).is_some()
                    },
                ));
            }
            match up {
                Ok(calls) => self.pending.extend(calls),
                Err(FxError::WorkerNotUp {
                    message, refused, ..
                }) => {
                    progress.failed(&name, "not up").await;
                    return Err(FxError::WorkerNotUp {
                        message: with_manifests(with_unfilled(message, &self.unfilled), [worker]),
                        tail: vm.log_tail(stack).await,
                        refused,
                    });
                }
                Err(error) => return Err(error),
            }
            tokio::time::sleep(SETTLE).await;
            if let Some(events) = events.as_ref().filter(|_| is_target) {
                let calls = observe::start(stack, events, &mut self.calls, &name, &self.observe);
                let calls = calls.await?;
                self.pending.extend(calls);
            }
            progress.done(&name, "ready").await;
            if !is_target {
                continue;
            }

            // What the target did at its start.
            self.fixtures.peers.quiet().await?;
            let vm = &mut self.vms[index];
            let flows = vm.flows(stack, Duration::ZERO).await?;
            let files = vm.files(stack).await?;
            self.pending.extend(self.calls.read(stack.client()).await?);
            let calls = std::mem::take(&mut self.pending);
            let parts = calls_of(
                &self.target,
                &calls,
                |id| self.calls.is_worker_function(id),
                &self.function_mocks,
            );
            let used_of_run = used_of_run(&parts, &self.fixtures);
            let snapshot = match &mut self.measure {
                Some(measure) => Some(measure.snapshot(vm, stack, "the start").await?),
                None => None,
            };
            let servers = self.fixtures.step(flows.found).await?;
            // The target can go on with its start: the first case has it.
            self.fixtures.go_on();
            started = Some(Started {
                mine: self.calls.functions_of(&self.target),
                step: Step {
                    found: servers.flows,
                    dns_only: flows.dns_only,
                    files,
                    calls: parts.calls,
                    not_own: parts.not_own,
                    delivered: parts.delivered,
                    called_by: parts.called_by,
                    reached: parts.reached,
                    engine: parts.engine,
                    mocked: parts.mocked,
                    used_of_run,
                    loose: parts.loose,
                    snapshot,
                    databases: servers.databases,
                    ..Step::default()
                },
            });
        }
        let mut started = started
            .ok_or_else(|| FxError::bad(format!("`{}` is not in its own run.", self.target)))?;
        // Each case function, of any worker of the run, before the first case.
        let case_ids = self.case_ids.clone();
        let up = self
            .calls
            .wait_up(stack.client(), &self.target, WORKER_UP, |reader| {
                reader.has_all(case_ids.iter().map(String::as_str))
            })
            .await;
        match up {
            Ok(calls) => self.pending.extend(calls),
            Err(FxError::WorkerNotUp { refused, .. }) => {
                let missing: Vec<&str> = case_ids
                    .iter()
                    .filter(|id| !self.calls.is_worker_function(id))
                    .map(String::as_str)
                    .collect();
                let why = self
                    .calls
                    .refusals()
                    .why_not_registered(|refused| {
                        let id = refused.function_id.as_deref();
                        id.is_some_and(|id| missing.contains(&id))
                    })
                    .map(|why| format!(" {why}"));
                let message = format!(
                    "no worker of the run registered the function of a case in {} s: {}.{}",
                    WORKER_UP.as_secs(),
                    missing.join(", "),
                    why.unwrap_or_default()
                );
                return Err(FxError::WorkerNotUp {
                    message: with_manifests(with_unfilled(message, &self.unfilled), &self.workers),
                    tail: self.vms[self.at].log_tail(stack).await,
                    refused,
                });
            }
            Err(error) => return Err(error),
        }
        // The target can register more while later workers start.
        started.mine = self.calls.functions_of(&self.target);
        for function_id in &self.called {
            own::by_record(&self.calls, &self.target, function_id)?;
        }
        for (case, own) in &self.connections {
            let name = own.name.as_ref();
            let is_worker = |name: &&String| self.workers.iter().any(|by| by.name == **name);
            let from = own.from_function.as_ref();
            let taken = (name.filter(is_worker))
                .or(from.filter(|from| self.calls.is_worker_function(from)));
            if let Some(taken) = taken {
                return Err(FxError::bad(format!(
                    "case `{case}`: the `connection` of its `caller` has `{taken}`, which is of a worker \
                     of this run."
                )));
            }
        }
        // The caller of each case that says no other one.
        let asked = json!({ "name": CLIENT_NAME });
        let check = stack.call("engine::workers::info", asked, SHORT).await;
        let id = check
            .as_ref()
            .ok()
            .and_then(|check| check["worker"]["id"].as_str());
        let Some(id) = id else {
            let why = check.as_ref().err().map(ToString::to_string);
            return Err(FxError::EngineFailed {
                message: format!(
                    "engine::workers::info gives no id for the connection of the check: {}",
                    why.unwrap_or_else(|| "its answer has none".into())
                ),
                log: None,
            });
        };
        self.answers.hide_caller(id);
        Ok(started)
    }

    async fn call_once(&mut self, run: CaseRun<'_>) -> Result<Step, FxError> {
        let stack = &self.stack;
        self.runs += 1;
        let with = if run.with_mocks {
            ", with its mocks"
        } else {
            ""
        };
        self.progress
            .working(
                &self.target,
                format!(
                    "run {}: {}, case `{}`{with}",
                    self.runs, run.function, run.case.name
                ),
            )
            .await;
        // Before the check looks at the record: what the function did at its end is of this case then.
        let beside = self.calls.still_open();
        let given: &[_] = if run.with_mocks { &run.case.mocks } else { &[] };
        self.mocks.give(given);
        self.fixtures.open(&run.case.down).await;
        // A fixture is not a mock: it is there in both runs of a case.
        let mut forwards = self.mocks.forwards();
        forwards.extend(self.fixtures.forwards());
        let vm = &mut self.vms[self.at];
        let port = vm.engine_port(stack);
        vm.policy(stack, NetworkMode::Observe, vec![port], forwards)
            .await?;
        self.pending.extend(self.calls.read(stack.client()).await?);
        let next = self.mocks.function_mocks();
        change_mocks(stack, &mut self.function_mocks, next, &mut self.pending).await?;
        self.fixtures.peers.open(&self.mocks).await?;
        let files_of_test = file_mocks(&run.case.mocks);
        for mock in &files_of_test {
            if run.with_mocks {
                vm.put_file(stack, mock).await?;
            } else {
                vm.remove_file(stack, &mock.path).await?;
            }
        }
        if !files_of_test.is_empty() {
            // A file of the test is not a write of the worker.
            vm.files(stack).await?;
        }

        let faults = &run.case.faults;
        // What the worker did to a file before the check changed it: the next listing cannot say it.
        let changed = program::change(stack, vm, &faults.before).await?;
        if let Some(supervisor) = &self.supervisor {
            // Also with no fault: the ones of the last case are gone.
            supervisor.set(stack, vm, faults).await?;
        }
        // What an earlier function still did is not of this case.
        self.pending.extend(self.calls.read(stack.client()).await?);
        let through = match &self.observers {
            Some(observers) => {
                let target = &self.target;
                observers.open(stack, &self.calls, target, run.case).await?
            }
            None => None,
        };
        self.calls.during(Some(run.function));
        let mut own = None;
        if let Some(CallFrom::Own(as_given)) = &run.case.caller {
            let opened = Connection::open(stack, as_given).await;
            let opened = opened.map_err(|why| {
                FxError::bad(stack.hide(format!(
                    "case `{}`: the check cannot open its connection: {why}.",
                    run.case.name
                )))
            });
            own = Some(opened?);
        }
        if let Some(own) = &own {
            self.answers.hide_caller(&own.id);
            if let Some(mocks) = self.function_mocks.with_caller(&own.id) {
                set_mocks(stack.client(), &mocks).await?;
            }
        }
        let relay = self.relay.as_ref().filter(|_| faults.has_relay());
        if let Some(relay) = relay {
            self.calls.open_cut(&self.target);
            relay.open(&faults.calls);
            relay.hold(&faults.waits);
        }
        let mut now = Now {
            stack,
            vm,
            target: &self.target,
            calls: &mut self.calls,
            fixtures: &mut self.fixtures,
            mocks: &self.function_mocks,
            hidden: self.answers.hidden(),
            measure: self.measure.as_mut(),
            is_apart: false,
            until: Until {
                files: changed,
                ..Until::default()
            },
            second: Vec::new(),
            done: BTreeSet::new(),
        };
        let mut late = None;
        let waits = relay.filter(|_| !faults.waits.is_empty());
        let answer = match (self.answers.payload(run.case), waits) {
            (Ok(payload), Some(relay)) => {
                let limit = CALL + Duration::from_millis(WAIT_MAX_MS) * 3;
                let by = (through.as_ref(), own.as_mut());
                let call = called(stack, run.case, by, payload, limit);
                let (answer, ended) = now
                    .call_with(run.function, call, limit, relay, faults)
                    .await?;
                late = ended;
                answer.map_err(|error| stack.hide(code_of(&error, self.answers.hidden())))
            }
            (Ok(payload), None) => {
                let by = (through.as_ref(), own.as_mut());
                let answer = called(stack, run.case, by, payload, CALL).await;
                answer.map_err(|error| stack.hide(code_of(&error, self.answers.hidden())))
            }
            // The worker gets no call: a payload with no value is not the case of the file.
            (Err(why), _) => Err(why),
        };
        let Now {
            until: mut earlier,
            mut second,
            done,
            is_apart,
            ..
        } = now;
        if let Some(through) = through {
            through.close().await;
        }
        if let Some(own) = &mut own {
            own.close(stack).await;
        }
        let mut answer = answer;
        let mut still_run = Vec::new();
        let left = own.as_ref().and_then(|own| own.left.as_ref());
        if left.is_some() || answer.as_ref().err().is_some_and(|why| why == NO_ANSWER) {
            // Nobody gets the answer, and the function runs until then: no call of it waits for a step.
            if let Some(relay) = relay {
                relay.let_all_go(GO_ON).await?;
            }
            self.pending.extend(self.calls.read(stack.client()).await?);
            let open = match left {
                Some(left) => left.calls.clone(),
                None => self.calls.not_answered(run.function),
            };
            let of = (run.function, &open[..]);
            let read = self.calls.read_to_answer(stack.client(), of, CALL);
            let (calls, is_answered) = read.await?;
            self.pending.extend(calls);
            still_run.extend((!is_answered).then_some(run.function));
            if let Some(left) = left {
                answer = Err(match is_answered {
                    true => left.why.clone(),
                    false => NO_ANSWER.into(),
                });
            }
        }
        // Of two runs, the one with the mocks is the case.
        let is_case = run.with_mocks != run.case.mocks.is_empty();
        if let Ok(answer) = &answer {
            self.answers.hide(&run.case.name, answer, is_case);
        }
        for answer in own.iter().flat_map(|own| &own.others) {
            self.answers.hide(&run.case.name, answer, is_case);
        }
        if is_case {
            self.answers.keep(&run.case.name, answer.as_ref().ok());
        }
        let (mut ok, mut error) = (answer.is_ok(), answer.err());
        if late.as_ref().is_some_and(|late| late.did_not_end) {
            (ok, error) = (false, Some("a second call that did not end".into()));
            still_run.extend(late.as_ref().map(|late| late.function.as_str()));
        }
        let mut happened = match &self.supervisor {
            Some(supervisor) if faults.has_program() => {
                let end = supervisor.late();
                while tokio::time::Instant::now() < end
                    && !supervisor.all_happened(stack, vm, faults).await?
                {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                supervisor.end(stack, vm, faults).await?
            }
            _ => Happened::default(),
        };
        self.pending.extend(earlier.calls);
        let of_the_case = self.pending.len();
        self.pending.extend(self.calls.read(stack.client()).await?);
        // Not from the answer: a worker can answer `FORBIDDEN` too.
        let refused = self.calls.unrouted();
        let mut still = Duration::ZERO;
        if let Some(relay) = relay {
            let settled = async {
                relay.let_all_go(GO_ON).await?;
                settle(relay, &mut self.calls, stack.client(), &self.target, LIMITS).await
            };
            let settled = match settled.await {
                Ok(settled) => settled,
                Err(error) => {
                    let step = format!("{}, case `{}`", run.function, run.case.name);
                    return Err(of_step(error, &step, vm.log_tail(stack).await));
                }
            };
            self.pending.extend(settled);
        }
        // The worker can hear that the connection closed.
        let observes = self.observe.iter().any(|o| o.refused.is_none());
        let has_event = run.observed || own.is_some() || observes;
        if has_event || self.calls.sends(&self.target) {
            tokio::time::sleep(OBSERVER).await;
            let new = self.calls.read(stack.client()).await?;
            if new.is_empty() {
                still = OBSERVER;
            }
            self.pending.extend(new);
        }
        if !self.fixtures.peers.is_empty() {
            self.fixtures.peers.quiet().await?;
            self.pending.extend(self.calls.read(stack.client()).await?);
            still = Duration::ZERO;
        }
        if let Some(relay) = relay {
            let taken = relay.close();
            self.calls.close_cut(taken.restarts);
            happened.calls = taken.happened;
            // Not of a call that comes too late: the check does no step for it.
            happened.waits = done;
            for call in &taken.stopped {
                // Its engine did not see this use of the peer.
                if let Some(at) = &call.peer {
                    earlier.tried.push(Flow {
                        protocol: "tcp".into(),
                        host: at.host.clone(),
                        port: at.port,
                        action: call_faults::OP.into(),
                        count: 1,
                    });
                    continue;
                }
                let of_engine = !self.calls.is_worker_function(&call.function_id)
                    && is_of_engine(stack, call).await;
                happened.stopped.insert(call.function_id.clone());
                self.pending
                    .push(self.calls.stopped(&self.target, call, of_engine));
            }
        }
        if let Some(relay) = &self.relay {
            relay.readable()?;
        }
        for function in still_run {
            let ids = self.calls.not_answered(function);
            let of = SlowCase {
                function: run.function.to_string(),
                case: run.case.name.clone(),
            };
            self.calls.leave_open(ids, &of);
        }
        self.calls.during(None);
        let mut calls = std::mem::take(&mut self.pending);
        let calls_of = |calls: &[RecordedCall]| {
            let is_worker_function = |id: &str| self.calls.is_worker_function(id);
            calls_of(
                &self.target,
                calls,
                is_worker_function,
                &self.function_mocks,
            )
        };
        // After the start of such a call, what the worker did is of nobody for sure.
        let late_calls = match late {
            Some(_) => calls.split_off(of_the_case),
            None => Vec::new(),
        };
        let parts = calls_of(&calls);
        let late_parts = calls_of(&late_calls);
        let flows = vm.flows(stack, still).await?;
        let taken = self.mocks.taken();
        if late.is_some() {
            // The engine of a peer does not say which call of the worker used it: it is of the case.
            let of_peers = self.fixtures.peers.step(&mut earlier.found);
            earlier.databases.extend(of_peers.peers);
            earlier.used.extend(of_peers.used);
        }
        let servers = self.fixtures.step(flows.found).await?;
        // The two do not wait for each other: one reads the disk, and one the counters.
        let measured = async {
            match &mut self.measure {
                Some(measure) => {
                    let step = format!("{}, case `{}`", run.function, run.case.name);
                    measure.snapshot(vm, stack, &step).await.map(Some)
                }
                None => Ok(None),
            }
        };
        let (files, snapshot) = tokio::join!(vm.files(stack), measured);
        let (files, snapshot) = (files?, snapshot?);
        let after = self.measure.as_ref().filter(|_| is_apart && late.is_none());
        let after_second = after.and_then(Measure::after).cloned();
        let mut rest = Until {
            found: servers.flows,
            tried: servers.tried,
            dns_only: flows.dns_only,
            databases: servers.databases,
            files,
            ..Until::default()
        };
        if run.with_mocks && !files_of_test.is_empty() {
            // The files of the test end with their run: the next case does not read them.
            for mock in &files_of_test {
                vm.remove_file(stack, &mock.path).await?;
            }
            vm.files(stack).await?;
        }
        if let Some(late) = late {
            let rest = std::mem::take(&mut rest);
            let hidden = self.answers.hidden();
            let of_run = used_of_run(&late_parts, &self.fixtures);
            second.push(Second {
                did_not_end: late.did_not_end,
                ..second_of(late.function, late.error, rest, late_parts, of_run, hidden)
            });
        }
        let of_run = used_of_run(&parts, &self.fixtures);
        let used = taken.used.into_iter().chain(parts.used);
        let of_second = second.iter().flat_map(|second| &second.step.used).copied();
        let used = used
            .chain(servers.used)
            .chain(earlier.used)
            .chain(of_second);
        let used: BTreeSet<usize> = used.collect();
        for second in &mut second {
            second.step.requests.clone_from(&taken.requests);
        }
        happened.tried_at.extend(earlier.tried);
        happened.tried_at.extend(rest.tried);
        let found = [earlier.found, rest.found].concat();
        let dns_only = [earlier.dns_only, rest.dns_only].concat();
        let databases = [earlier.databases, rest.databases].concat();
        let files = [earlier.files, rest.files].concat();
        Ok(Step {
            ok,
            error,
            found,
            dns_only,
            files,
            requests: taken.requests,
            calls: parts.calls,
            not_own: parts.not_own,
            delivered: parts.delivered,
            called_by: parts.called_by,
            reached: parts.reached,
            refused,
            mocked: parts.mocked,
            used: used.into_iter().collect(),
            used_of_run: of_run,
            loose: parts.loose,
            snapshot,
            after_second,
            engine: parts.engine,
            databases: with_no_value(databases, self.answers.hidden()),
            happened,
            second,
            beside,
        })
    }

    /// After the last case: what waited since its end, and what comes soon after.
    async fn databases_left(&mut self) -> Result<Vec<DbSeen>, FxError> {
        if self.fixtures.forwards().is_empty() && !self.one_of_many {
            return Ok(Vec::new());
        }
        self.fixtures.open(&[]).await;
        tokio::time::sleep(AFTER).await;
        let left = self.fixtures.left(&self.stack).await?;
        let counts = self.one_of_many || self.fixtures.has_uses();
        if let Some(measure) = self.measure.as_mut().filter(|_| counts) {
            // No line counts as run by it. It shows whose the late uses can be, and where a place
            // must be known.
            let snapshot = measure.snapshot(&self.vms[self.at], &self.stack, "after the last case");
            self.lines_left = snapshot.await.ok().map(|snapshot| snapshot.last);
        }
        Ok(with_no_value(left, self.answers.hidden()))
    }

    async fn clear(&mut self) -> Result<(), FxError> {
        let stack = &self.stack;
        self.mocks.give(&[]);
        let vm = &self.vms[self.at];
        let (port, forwards) = (vm.engine_port(stack), self.fixtures.forwards());
        vm.policy(stack, NetworkMode::Observe, vec![port], forwards)
            .await?;
        self.pending.extend(self.calls.read(stack.client()).await?);
        let next = self.mocks.function_mocks();
        self.fixtures.peers.open(&self.mocks).await?;
        change_mocks(stack, &mut self.function_mocks, next, &mut self.pending).await
    }

    async fn stop(&mut self) {
        self.progress.phase("stopping the VMs").await;
        let stack = &self.stack;
        let workers = futures::future::join_all(self.vms.iter().map(|vm| vm.stop(stack)));
        tokio::join!(workers, self.fixtures.stop(stack));
    }
}

/// Gives the mocks `next` to the engine, in the place of `mocks`, which answered the calls of
/// `pending`.
async fn change_mocks(
    stack: &Stack,
    mocks: &mut FunctionMocks,
    next: FunctionMocks,
    pending: &mut [RecordedCall],
) -> Result<(), FxError> {
    for place in pending.iter_mut().filter_map(|call| call.mock.as_mut()) {
        mocks.carry(place, &next);
    }
    *mocks = next;
    set_mocks(stack.client(), mocks).await
}

/// The mocks of the run that answered on the engine of the check, and on the ones of the peers.
fn used_of_run(here: &CallParts, fixtures: &Running) -> Vec<usize> {
    let used = &here.used_of_run | &fixtures.peers.used_of_run;
    used.into_iter().collect()
}

/// What the worker did until a time in a case.
#[derive(Default)]
struct Until {
    calls: Vec<RecordedCall>,
    found: Vec<Flow>,
    /// The connections to a service that is down.
    tried: Vec<Flow>,
    dns_only: Vec<String>,
    databases: Vec<DbSeen>,
    files: Vec<FileChange>,
    /// The mocks that a fixture used.
    used: Vec<usize>,
}

/// The statements of `databases` with no value of a case.
fn with_no_value(mut databases: Vec<DbSeen>, hidden: &Hidden) -> Vec<DbSeen> {
    for text in databases.iter_mut().flat_map(|one| &mut one.unexplained) {
        if let Cow::Owned(clean) = hidden.name(text) {
            *text = clean;
        }
    }
    databases
}

impl Until {
    fn add(&mut self, more: Until) {
        self.calls.extend(more.calls);
        self.found.extend(more.found);
        self.tried.extend(more.tried);
        self.dns_only.extend(more.dns_only);
        self.databases.extend(more.databases);
        self.files.extend(more.files);
        self.used.extend(more.used);
    }
}

/// The case that runs, while a call of `during` can wait.
struct Now<'a> {
    stack: &'a Stack,
    vm: &'a mut Vm,
    target: &'a str,
    calls: &'a mut CallsReader,
    fixtures: &'a mut Running,
    mocks: &'a FunctionMocks,
    hidden: &'a Hidden,
    measure: Option<&'a mut Measure>,
    /// Each second call ended, and the coverage has the lines that ran after the last one apart.
    is_apart: bool,
    /// What the worker did outside of the second calls.
    until: Until,
    second: Vec<Second>,
    /// The places in `waits` of the calls whose steps are done.
    done: BTreeSet<usize>,
}

/// A second call that goes on after its step: it did not end while the call waited, or its
/// step has `"wait": false`.
struct Late<'a> {
    function: String,
    call: BoxFuture<'a, Result<Value, iii_sdk::Error>>,
    is_stuck: bool,
}

/// The answer of such a call, for which the check waits at the end of the case. None: it did not end.
async fn answer_of(late: &mut Late<'_>) -> Option<Result<Value, iii_sdk::Error>> {
    let limit = if late.is_stuck { CALL } else { AT_THE_END };
    let answer = tokio::time::timeout(limit, &mut late.call).await;
    // The limit of the call itself can end in this time too, and then the function can still run.
    let is_end = |answer: &_| !matches!(answer, Err(iii_sdk::Error::Timeout));
    answer
        .ok()
        .filter(|answer| !late.is_stuck && is_end(answer))
}

/// Waits for `steps`, and `call` goes on at the same time: its connection has times of its own.
async fn with_steps<T, R>(
    mut call: Pin<&mut impl Future<Output = T>>,
    answer: &mut Option<T>,
    steps: impl Future<Output = R>,
) -> R {
    tokio::pin!(steps);
    loop {
        tokio::select! {
            biased;
            done = &mut call, if answer.is_none() => *answer = Some(done),
            done = &mut steps => return done,
        }
    }
}

/// The end of such a call.
struct Ended {
    function: String,
    error: Option<String>,
    did_not_end: bool,
}

/// A second call, with what the worker did in it.
fn second_of(
    function: String,
    error: Option<String>,
    until: Until,
    parts: CallParts,
    used_of_run: Vec<usize>,
    hidden: &Hidden,
) -> Second {
    Second {
        function,
        step: Step {
            ok: error.is_none(),
            error,
            found: until.found,
            dns_only: until.dns_only,
            files: until.files,
            databases: with_no_value(until.databases, hidden),
            calls: parts.calls,
            not_own: parts.not_own,
            delivered: parts.delivered,
            called_by: parts.called_by,
            reached: parts.reached,
            mocked: parts.mocked,
            used: parts.used.into_iter().chain(until.used).collect(),
            used_of_run,
            loose: parts.loose,
            engine: parts.engine,
            happened: Happened {
                tried_at: until.tried,
                ..Happened::default()
            },
            ..Step::default()
        },
        did_not_end: false,
    }
}

impl<'a> Now<'a> {
    /// What the worker did since the last look. Not what it did at a peer: the engine of the peer
    /// records it later, so it is of the function of the case, at the end of the step.
    async fn look(&mut self) -> Result<Until, FxError> {
        let flows = self.vm.flows(self.stack, Duration::ZERO).await?;
        let servers = self.fixtures.look(flows.found).await?;
        Ok(Until {
            calls: self.calls.read(self.stack.client()).await?,
            found: servers.flows,
            tried: servers.tried,
            dns_only: flows.dns_only,
            databases: servers.databases,
            files: self.vm.files(self.stack).await?,
            used: servers.used.into_iter().collect(),
        })
    }

    /// The call of the case, with what `during` does in it. After a second call that did not end
    /// there are no more steps.
    async fn call_with(
        &mut self,
        function: &str,
        call: impl Future<Output = Result<Value, iii_sdk::Error>>,
        limit: Duration,
        relay: &Relay,
        faults: &Faults,
    ) -> Result<(Result<Value, iii_sdk::Error>, Option<Ended>), FxError> {
        tokio::pin!(call);
        let mut answer = None;
        let mut late: Option<Late<'a>> = None;
        let mut end = tokio::time::Instant::now() + limit;
        loop {
            let waiting = tokio::select! {
                biased;
                done = &mut call, if answer.is_none() => {
                    answer = Some(done);
                    // A queue or a timer can come to its call after the answer.
                    end = tokio::time::Instant::now() + LATE;
                    if relay.is_done() {
                        break;
                    }
                    continue;
                }
                waiting = relay.waiting() => waiting,
                () = tokio::time::sleep_until(end), if answer.is_some() => break,
            };
            let had_answer = answer.is_some();
            let steps = waiting.iter().flat_map(|at| &faults.waits[*at].steps);
            let steps = self.steps(steps, function, limit, &mut late);
            with_steps(call.as_mut(), &mut answer, steps).await?;
            if !had_answer && answer.is_some() {
                end = tokio::time::Instant::now() + LATE;
            }
            if !late.as_ref().is_some_and(|late| late.is_stuck) {
                self.done.extend(&waiting);
            }
            relay.go(&waiting);
            if answer.is_some() && relay.is_done() {
                break;
            }
        }
        // Its end is in this step, and not in the next case.
        let late = match late {
            None => None,
            Some(mut late) => {
                let answer = answer_of(&mut late).await;
                let did_not_end = answer.is_none();
                let error = match answer {
                    Some(answer) => {
                        let error = answer.err().map(|e| code_of(&e, self.hidden));
                        error.map(|error| self.stack.hide(error))
                    }
                    None if late.is_stuck => Some(NO_ANSWER.to_string()),
                    None => Some(NOT_AT_THE_END.to_string()),
                };
                Some(Ended {
                    function: late.function,
                    error,
                    did_not_end,
                })
            }
        };
        let answer = answer.unwrap_or(Err(iii_sdk::Error::Timeout));
        Ok((answer, late))
    }

    /// Does the steps of a call that waits.
    async fn steps<'s>(
        &mut self,
        steps: impl Iterator<Item = &'s Change>,
        function: &str,
        limit: Duration,
        late: &mut Option<Late<'a>>,
    ) -> Result<(), FxError> {
        for step in steps {
            if late.as_ref().is_some_and(|late| late.is_stuck) {
                break;
            }
            match step {
                Change::Wait { ms } => {
                    tokio::time::sleep(Duration::from_millis(*ms)).await;
                }
                Change::Call {
                    function: other,
                    payload,
                    wait: true,
                } => *late = self.second_call(function, other, payload).await?,
                Change::Call {
                    function: other,
                    payload,
                    wait: false,
                } => *late = Some(self.late_call(other, payload, limit).await?),
                step => {
                    let steps = std::slice::from_ref(step);
                    let before = program::change(self.stack, self.vm, steps).await?;
                    self.until.files.extend(before);
                }
            }
        }
        Ok(())
    }

    /// Starts a call of the check that goes on while the call of the case does.
    async fn late_call(
        &mut self,
        other: &str,
        payload: &Json,
        limit: Duration,
    ) -> Result<Late<'a>, FxError> {
        // What the worker did until now is of the case.
        let until = self.look().await?;
        self.until.add(until);
        // After the look: the record is of now.
        own::check(self.stack, self.calls, self.target, other).await?;
        let payload = serde_json::to_value(payload).unwrap_or(Value::Null);
        let call = self.stack.start_call(other, payload, limit);
        Ok(Late {
            function: other.to_string(),
            call: Box::pin(async move { call.await.unwrap_or(Err(iii_sdk::Error::Timeout)) }),
            is_stuck: false,
        })
    }

    /// A call of the check while a call of the worker waits in the call of `function`, with its own
    /// evidence.
    async fn second_call(
        &mut self,
        function: &str,
        other: &str,
        payload: &Json,
    ) -> Result<Option<Late<'a>>, FxError> {
        // What the worker did until now is of the case.
        let until = self.look().await?;
        self.until.add(until);
        self.is_apart = false;

        // After the look: the record is of now.
        own::check(self.stack, self.calls, self.target, other).await?;
        self.calls.during(Some(other));
        let payload = serde_json::to_value(payload).unwrap_or(Value::Null);
        let stack = self.stack;
        let mut late = Late {
            function: other.to_string(),
            call: Box::pin({
                let other = other.to_string();
                let limit = Duration::from_millis(WAIT_MAX_MS) + CALL;
                async move { stack.call(&other, payload, limit).await }
            }),
            is_stuck: true,
        };
        let limit = Duration::from_millis(WAIT_MAX_MS);
        let answer = tokio::time::timeout(limit, &mut late.call).await;
        let Ok(answer) = answer else {
            // Its evidence is what the worker does from now on: see `Second::did_not_end`.
            self.calls.during(Some(function));
            return Ok(Some(late));
        };
        let error = answer.err();
        let error = error.map(|e| self.stack.hide(code_of(&e, self.hidden)));
        if self.measure.is_some() {
            // It can go on for a short time after its answer.
            tokio::time::sleep(LIMITS.quiet).await;
        }
        let until = self.look().await?;
        if let Some(measure) = &mut self.measure {
            self.is_apart = measure.mark(self.vm, self.stack).await?;
        }
        self.calls.during(Some(function));
        let parts = calls_of(
            self.target,
            &until.calls,
            |id| self.calls.is_worker_function(id),
            self.mocks,
        );
        let of_run = used_of_run(&parts, self.fixtures);
        let second = second_of(late.function, error, until, parts, of_run, self.hidden);
        self.second.push(second);
        Ok(None)
    }
}

/// The call of a case, from the check, from its observer or from a connection of its own.
async fn called(
    stack: &Stack,
    case: &Case,
    (through, own): (Option<&Through>, Option<&mut Connection>),
    payload: Value,
    limit: Duration,
) -> Result<Value, iii_sdk::Error> {
    match (through, own) {
        (Some(through), _) => through.call(stack, case, payload, limit).await,
        (_, Some(own)) => stack.call_from(own, case, payload, limit).await,
        _ => stack.call_case(case, payload, limit).await,
    }
}

/// Whether the engine itself has the function of a call that it did not get.
async fn is_of_engine(stack: &Stack, call: &Stopped) -> bool {
    let mut asked = json!({ "function_id": call.function_id });
    if let Some(namespace) = &call.namespace {
        asked["namespace"] = json!(namespace);
    }
    stack
        .call("engine::functions::info", asked, SHORT)
        .await
        .is_ok()
}

/// An error of the step of a case, with the end of the log of the worker.
fn of_step(error: FxError, step: &str, log: String) -> FxError {
    match error {
        FxError::BadRequest(message) => FxError::bad(format!("{step}: {message}")),
        FxError::WorkerNotUp {
            message, refused, ..
        } => FxError::WorkerNotUp {
            message: format!("{step}: {message}"),
            tail: log,
            refused,
        },
        FxError::EngineFailed { message, log } => FxError::EngineFailed {
            message: format!("{step}: {message}"),
            log,
        },
        other => other,
    }
}

fn catalog_error(function_id: &str, why: &str) -> FxError {
    FxError::EngineFailed {
        message: format!(
            "the engine did not describe `{function_id}` (engine::functions::info): {why}"
        ),
        log: None,
    }
}

/// The case functions that the target has at its turn in the start: each one
/// but those named after a worker that starts later (`<worker>::...`).
fn cases_at_its_turn(case_ids: &[String], later: &[&str]) -> Vec<String> {
    case_ids
        .iter()
        .filter(|id| {
            !later.iter().any(|worker| {
                id.strip_prefix(worker)
                    .is_some_and(|rest| rest.starts_with("::"))
            })
        })
        .cloned()
        .collect()
}

/// The error, with the folder of the logs of the check and the end of the
/// log that says the most.
fn noted(error: FxError, logs: &Path) -> FxError {
    let note = |log: &Path| {
        let tail = stack::tail(log, LOG_LINES);
        let mut text = String::new();
        if !tail.trim().is_empty() {
            text.push_str(&format!("\nThe end of {}:\n{tail}", log.display()));
        }
        text.push_str(&format!(
            "\nThe logs of the check are in {}.",
            logs.display()
        ));
        text
    };
    let engine = logs.join("engine.log");
    let adapter = logs.join("adapter.log");
    match error {
        FxError::EngineFailed { message, log } => FxError::EngineFailed {
            message: message + &note(&engine),
            log: log.map(|_| engine.clone()),
        },
        FxError::NoSandbox(message) => FxError::NoSandbox(message + &note(&adapter)),
        FxError::WorkerNotUp {
            message,
            tail,
            refused,
        } => FxError::WorkerNotUp {
            message: format!("{message} The logs of the check are in {}.", logs.display()),
            tail,
            refused,
        },
        FxError::CoverageLost(message) => FxError::CoverageLost(format!(
            "{message}\nThe logs of the check are in {}.",
            logs.display()
        )),
        FxError::BuildFailed {
            message,
            log: None,
            tail,
        } => FxError::BuildFailed {
            message: format!(
                "{message}. The logs of the check are in {}.",
                logs.display()
            ),
            log: None,
            tail,
        },
        other => other,
    }
}

impl Live {
    /// Reads the record, and says if the target has no function now.
    async fn reads_gone(&mut self) -> Result<bool, FxError> {
        let calls = self.calls.read(self.stack.client()).await?;
        self.pending.extend(calls);
        Ok(self.calls.is_gone(&self.target))
    }
}

impl Driver for Live {
    async fn start(&mut self) -> Result<Started, RunError> {
        Ok(self.start_all().await?)
    }

    async fn catalog(
        &mut self,
        functions: &BTreeSet<String>,
    ) -> Result<IndexMap<String, Json>, RunError> {
        if functions.is_empty() {
            return Ok(IndexMap::new());
        }
        let stack = &self.stack;
        // Catch republications since start using the same cursor. Calls read
        // along the way still belong to the next step.
        self.pending.extend(self.calls.read(stack.client()).await?);
        let mut out = IndexMap::new();
        for function_id in functions {
            let invalid = |why| catalog_error(function_id, why);
            let (namespace, owner_id) =
                recorded_identity(&self.calls, function_id, &self.target).map_err(invalid)?;
            let reply = stack
                .call(
                    "engine::functions::info",
                    json!({ "function_id": function_id, "namespace": namespace }),
                    SHORT,
                )
                .await;
            let reply = reply.map_err(|error| catalog_error(function_id, &error.to_string()))?;
            let detail = publication_detail(function_id, namespace, &self.target, owner_id, reply)
                .map_err(invalid)?;
            out.insert(function_id.clone(), detail);
        }
        Ok(out)
    }

    async fn call(&mut self, run: CaseRun<'_>) -> Result<Step, RunError> {
        Ok(self.call_once(run).await?)
    }

    async fn clear_mocks(&mut self) -> Result<(), RunError> {
        Ok(self.clear().await?)
    }

    async fn databases_left(&mut self) -> Result<Vec<DbSeen>, RunError> {
        Ok(Live::databases_left(self).await?)
    }

    async fn lines_left(&mut self) -> Option<RanLines> {
        self.lines_left.take()
    }

    async fn refused(&mut self) -> Result<bool, RunError> {
        wait_back(self, |live| live.reads_gone().boxed()).await?;
        self.calls.read_events(self.stack.client()).await?;
        self.progress.done(&self.target, "checked").await;
        Ok(self.calls.refused(&self.target))
    }

    fn after_last(&mut self) -> Step {
        let mut calls = std::mem::take(&mut self.pending);
        calls.extend(self.calls.unread());
        let parts = calls_of(
            &self.target,
            &calls,
            |id| self.calls.is_worker_function(id),
            &self.function_mocks,
        );
        Step {
            used_of_run: used_of_run(&parts, &self.fixtures),
            calls: parts.calls,
            not_own: parts.not_own,
            called_by: parts.called_by,
            reached: parts.reached,
            engine: parts.engine,
            mocked: parts.mocked,
            loose: parts.loose,
            ..Step::default()
        }
    }

    async fn hosted(&mut self, functions: &BTreeSet<String>) -> Result<BTreeSet<String>, RunError> {
        let mut out = BTreeSet::new();
        for function_id in functions {
            if self.calls.is_worker_function(function_id) {
                continue;
            }
            let reply = self
                .stack
                .call(
                    "engine::functions::info",
                    json!({ "function_id": function_id }),
                    SHORT,
                )
                .await;
            if is_hosted(function_id, reply)? {
                out.insert(function_id.clone());
            }
        }
        Ok(out)
    }

    async fn registered(&mut self) -> Result<IndexMap<String, String>, RunError> {
        Ok(self.calls.registered())
    }

    fn hidden(&self) -> Hidden {
        self.answers.hidden().clone()
    }

    fn refusals(&mut self) -> Refusals {
        self.calls.undecided();
        let mut refusals = Refusals {
            gone: self.calls.is_gone(&self.target),
            ..self.calls.refusals().clone()
        };
        let unobserved = std::mem::take(&mut refusals.unobserved).into_iter();
        refusals.unobserved = unobserved
            .map(|(function, why)| (function, self.stack.hide(why)))
            .collect();
        for act in self.fixtures.peers.acts() {
            refusals.add_act(act);
        }
        refusals
    }
}

/// How a case failed: the code of the error only.
fn code_of(error: &iii_sdk::Error, hidden: &Hidden) -> String {
    let is_code = |code: &&str| {
        let plain = |c: char| c.is_ascii_alphanumeric() || "_-.:".contains(c);
        (1..=40).contains(&code.len()) && code.chars().all(plain)
    };
    match error {
        // Not by its code: a worker can answer `TIMEOUT` too.
        iii_sdk::Error::Timeout => NO_ANSWER.into(),
        // The engine and each SDK name this page. A worker has a limit of its own too, with the
        // same code.
        _ if error.code() == Some("payload_too_large")
            && error.to_string().contains("streaming#payload-size") =>
        {
            TOO_LARGE.into()
        }
        _ => match error.code().filter(is_code) {
            Some(code) => format!("the error `{}`", hidden.name(code)),
            None => "an error".into(),
        },
    }
}

/// Asks `is_gone` until it says no: a worker can connect again. The first time has no limit here,
/// and the other ones end [`BACK`] after the start. `is_gone` can stop at each `await`.
async fn wait_back<T: Send>(
    of: &mut T,
    is_gone: impl for<'a> Fn(&'a mut T) -> BoxFuture<'a, Result<bool, FxError>>,
) -> Result<(), FxError> {
    let end = tokio::time::Instant::now() + BACK;
    if !is_gone(of).await? {
        return Ok(());
    }
    let polls = async {
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if !is_gone(of).await? {
                return Ok(());
            }
        }
    };
    tokio::time::timeout_at(end, polls).await.unwrap_or(Ok(()))
}

/// `message` of a worker that is not up, with each reason of [`unfilled`].
fn with_unfilled(message: String, unfilled: &[String]) -> String {
    let texts = std::iter::once(&message).chain(unfilled);
    texts.map(String::as_str).collect::<Vec<_>>().join(" ")
}

/// The engine has a function that no worker of the run registered: it hosts
/// it. A function that it does not have is of no worker of the run.
fn is_hosted(function_id: &str, reply: Result<Value, iii_sdk::Error>) -> Result<bool, FxError> {
    match reply {
        Err(iii_sdk::Error::Remote { code, .. }) if code == "NOT_FOUND" => Ok(false),
        Ok(Value::Object(_)) => Ok(true),
        Ok(other) => Err(catalog_error(
            function_id,
            &format!("it answered {other}, not an object"),
        )),
        Err(error) => Err(catalog_error(function_id, &error.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The files of a failed check stay: a worker logs what it likes.
    #[test]
    fn no_log_has_a_value_of_a_case() {
        let logs = tempfile::tempdir().expect("a folder");
        let write = |name: &str, bytes: &[u8]| {
            std::fs::write(logs.path().join(name), bytes).expect("a log");
        };
        let read = |name: &str| std::fs::read(logs.path().join(name)).expect("a log");
        write("w.log", b"commit 7f3a91c2-0b1d-4e5f \xff\n");
        write("other.log", b"nothing \xff\n");
        std::fs::create_dir(logs.path().join("folder")).expect("a folder");
        let mut hidden = Hidden::default();
        hidden.take("begin", "/id", &json!("7f3a91c2-0b1d-4e5f"));
        hide_logs(logs.path(), &hidden);
        assert_eq!(
            String::from_utf8_lossy(&read("w.log")),
            "commit <take begin /id> \u{fffd}\n"
        );
        assert_eq!(read("other.log"), b"nothing \xff\n");
    }

    #[test]
    fn an_error_in_a_step_names_the_step() {
        let failed = FxError::EngineFailed {
            message: "it did not go on.".into(),
            log: None,
        };
        let error = of_step(failed, "shop::sell, case `sold out`", String::new());
        let text = "shop::sell, case `sold out`: it did not go on.";
        assert!(error.to_string().contains(text), "{error}");
    }

    #[test]
    fn a_result_keeps_its_warnings_and_gets_those_of_the_coverage() {
        let checked = Checked {
            warnings: vec!["of the run".into()],
            ..Checked::default()
        };
        let boundary = Chosen {
            boundary: boundary::Boundary::Vm,
            why: "asked".into(),
        };
        let done = finished(checked, vec!["left out".into()], Some(boundary.clone()));
        assert_eq!(done.warnings, ["of the run", "left out"]);
        assert_eq!(done.boundary, Some(boundary));
    }

    /// A worker that connects again at the end of the run has time for it. One that is there
    /// costs no time, and one that stopped is waited for once.
    #[tokio::test(start_paused = true)]
    async fn a_worker_that_is_gone_has_a_few_seconds_to_come_back() {
        for (gone_for, waits) in [(0, 0), (1500, 1500), (60_000, 5000)] {
            let start = tokio::time::Instant::now();
            let mut asked = 0_u64;
            let done = wait_back(&mut asked, |asked| {
                *asked += 1;
                async move { Ok(start.elapsed() < Duration::from_millis(gone_for)) }.boxed()
            });
            done.await.expect("a wait");
            assert_eq!(start.elapsed(), Duration::from_millis(waits));
            assert_eq!(asked, waits / 250 + 1);
        }
        // Each poll takes 3 s: the second one ends with the time. The first one has no limit.
        for (first, ends) in [(3, 5), (9, 9)] {
            let start = tokio::time::Instant::now();
            let mut asked = 0_u64;
            let done = wait_back(&mut asked, |asked| {
                *asked += 1;
                let takes = if *asked == 1 { first } else { 3 };
                async move {
                    tokio::time::sleep(Duration::from_secs(takes)).await;
                    Ok(true)
                }
                .boxed()
            });
            done.await.expect("a wait");
            assert_eq!(start.elapsed(), Duration::from_secs(ends));
        }
    }

    /// The connection of a case says its name, and closes, at its own time: also in a step that waits.
    #[tokio::test(start_paused = true)]
    async fn the_call_of_a_case_goes_on_while_the_steps_run() {
        let start = tokio::time::Instant::now();
        let after = |ms| tokio::time::sleep(Duration::from_millis(ms));
        let named = std::cell::Cell::new(None);
        let call = async {
            after(20).await;
            named.set(Some(start.elapsed()));
            after(500).await;
        };
        tokio::pin!(call);
        let mut answer = None;
        with_steps(call.as_mut(), &mut answer, after(200)).await;
        assert_eq!(named.get(), Some(Duration::from_millis(20)));
        assert_eq!(
            (answer, start.elapsed()),
            (None, Duration::from_millis(200))
        );
        // The answer can come in a step, and the step still ends.
        with_steps(call.as_mut(), &mut answer, after(1000)).await;
        assert_eq!(
            (answer, start.elapsed()),
            (Some(()), Duration::from_millis(1200))
        );
    }

    /// The case and its late call both have no answer, and the two have the same limit: the late call
    /// ends with it a moment after the case. That is no answer of the function.
    #[tokio::test(start_paused = true)]
    async fn a_late_call_that_comes_to_its_limit_did_not_end() {
        let remote = || iii_sdk::Error::Remote {
            code: "TIMEOUT".into(),
            message: String::new(),
            stacktrace: None,
            details: None,
        };
        let answer = async |is_stuck: bool, ms: u64, answer: Result<Value, iii_sdk::Error>| {
            let mut late = Late {
                function: "w::g".into(),
                call: Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    answer
                }),
                is_stuck,
            };
            let start = tokio::time::Instant::now();
            let answer = answer_of(&mut late).await;
            (answer.map(|answer| answer.is_ok()), start.elapsed())
        };
        let ms = Duration::from_millis;
        let no_answer = || Err(iii_sdk::Error::Timeout);
        assert_eq!(answer(false, 500, no_answer()).await, (None, ms(500)));
        assert_eq!(answer(false, 60_000, no_answer()).await, (None, AT_THE_END));
        assert_eq!(
            answer(false, 60_000, Ok(json!(1))).await,
            (None, AT_THE_END)
        );
        assert_eq!(answer(true, 500, Ok(json!(1))).await, (None, ms(500)));
        // An answer of the worker is an end, also an error with that code.
        assert_eq!(
            answer(false, 500, Ok(json!(1))).await,
            (Some(true), ms(500))
        );
        assert_eq!(
            answer(false, 500, Err(remote())).await,
            (Some(false), ms(500))
        );
    }

    /// The text of an error can have a secret, and a worker can put any text in its code.
    #[test]
    fn a_failed_case_shows_only_the_code_of_its_error() {
        let remote = |code: &str| iii_sdk::Error::Remote {
            code: code.into(),
            message: "TOP-SECRET".into(),
            stacktrace: None,
            details: None,
        };
        let mut hidden = Hidden::default();
        hidden.take("begin", "/id", &json!("4821"));
        let code = |error: &iii_sdk::Error| code_of(error, &hidden);
        assert_eq!(code(&remote("NO_4821")), "the error `NO_<take begin /id>`");
        assert_eq!(code(&remote("NOT_FOUND")), "the error `NOT_FOUND`");
        for text in ["TOP SECRET", "", &"a".repeat(41)] {
            assert_eq!(code(&remote(text)), "an error");
        }
        assert_eq!(code(&remote("TIMEOUT")), "the error `TIMEOUT`");
        assert_eq!(code(&iii_sdk::Error::Timeout), NO_ANSWER);
        assert_eq!(NO_ANSWER, format!("no answer in {} s", CALL.as_secs()));
        let at_the_end = format!("no answer in {} s after", AT_THE_END.as_secs());
        assert!(NOT_AT_THE_END.starts_with(&at_the_end));
        // A worker can have the same code for a limit of its own.
        let own = remote("payload_too_large");
        assert_eq!(code(&own), "the error `payload_too_large`");
        let message = "Serialized JSON envelope is 9 bytes; target worker accepts up to 8 bytes. Use streams for larger payloads: https://iii.dev/docs/creating-workers/streaming#payload-size";
        let of_a_message = iii_sdk::Error::Remote {
            code: "payload_too_large".into(),
            message: message.into(),
            stacktrace: None,
            details: None,
        };
        assert_eq!(code(&of_a_message), TOO_LARGE);
    }

    #[test]
    fn only_a_python_worker_leaves_out_the_python_caches() {
        assert!(is_python(Some(Tool::CoveragePy)));
        for tool in [None, Some(Tool::V8), Some(Tool::GoCover), Some(Tool::Llvm)] {
            assert!(!is_python(tool), "{tool:?}");
        }
    }

    /// The compose file is of the operator; `cases.json` is a file of the worker.
    #[test]
    fn only_the_references_of_the_compose_file_expand() {
        let root = tempfile::tempdir().expect("dir");
        let write = |path: &str, text: &str| {
            let path = root.path().join(path);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            std::fs::write(path, text).expect("write");
        };
        write(
            "worker-compose.yaml",
            "containers:\n  web:\n    worker: path://./web\n    start_after: [other]\n    \
             config_override:\n      db: {url: 'pg://${DB_USER}:${DB_PASSWORD:x}@db'}\n  \
             other:\n    worker: path://./other\n    \
             config_override: {keys: ['open ${', '${API_KEY}']}\n",
        );
        for name in ["web", "other"] {
            write(
                &format!("{name}/iii.worker.yaml"),
                &format!("name: {name}\nlanguage: javascript\nscripts:\n  start: node w.js\n"),
            );
            write(&format!("{name}/w.js"), "");
            write(
                &format!("{name}/cases.json"),
                r#"{"config": {"a": "${OF_THE_CASES}"}, "cases": [{"function": "web::get"}]}"#,
            );
        }
        let compose = target::load_compose(&root.path().join("worker-compose.yaml"));
        let compose = compose.expect("a compose file");
        let target = target::read_target("web", root.path(), Some(&compose)).expect("a target");
        assert_eq!(
            references(&target.members),
            ["API_KEY", "DB_PASSWORD", "DB_USER"]
                .map(String::from)
                .into()
        );
        // The listener of the workers has the same ones, for each worker alone.
        let armed = |name: &str| -> Vec<String> {
            let member = target.members.iter().find(|member| member.name == name);
            references_in(&member.expect("a member").config)
                .into_iter()
                .map(|reference| reference.value)
                .collect()
        };
        assert_eq!(armed("web"), ["pg://${DB_USER}:${DB_PASSWORD:x}@db"]);
        assert_eq!(armed("other"), ["${API_KEY}"]);
    }

    /// A reference that the engine does not expand leaves the worker with no configuration: the
    /// check says which one, where it is written, and what to do. Never the text beside it.
    #[test]
    fn a_reference_that_does_not_expand_says_where_it_is_written() {
        // At another place, or in another string, a variable of the operator does not expand.
        let cases = json!({
            "token": "CANARY ${TOKEN}", "db": {"url": "${HOME}/x", "ok": "${X:y}"}, "same": "${HOME}",
        });
        let compose = json!({
            "hosts": ["a", "${HOST}"], "home": "${HOME}-${HOST:x}", "same": "${HOME}", "db": {"url": "${HOME}"},
        });
        let mut value = compose.clone();
        let entry = value.as_object_mut().expect("a map");
        entry.extend(cases.as_object().expect("a map").clone());
        entry.insert("key".into(), "${KEY}-${HOME}-${LOG:x}".into());
        let (cases, compose) = (config_references(&cases), config_references(&compose));
        let mut texts = unfilled("w", &value, &cases, &compose, |name| name == "HOME");
        texts.sort();
        let closed = |reference: &str, at: &str, from: &str, to_do: &str| {
            format!(
                "the configuration of `w` has {reference} at `{at}`, from {from}, and a check \
                 expands only a reference of the `config_override` of the compose file: the \
                 worker gets no configuration (FORBIDDEN). {to_do}"
            )
        };
        let in_cases = |reference: &str, at: &str| {
            closed(
                reference,
                at,
                "the `config` of cases.json",
                "Write a value there, or put the reference in the `config_override` of the \
                 compose file.",
            )
        };
        assert_eq!(
            texts,
            [
                in_cases("${HOME}", "db.url"),
                "the configuration of `w` has ${HOST} at `hosts[1]`, from the `config_override` of \
                 the compose file, and the engine of the check has no value for it: the worker \
                 gets no configuration (EXPAND_FAILED). Set the variable in the environment of \
                 the daemon, or write `${NAME:default}` there."
                    .to_string(),
                closed(
                    "${KEY}, ${HOME}, ${LOG}",
                    "key",
                    "a default of the worker",
                    "Give the key a value in the `config` of cases.json, or put the reference in \
                     the `config_override` of the compose file."
                ),
                in_cases("${TOKEN}", "token"),
                in_cases("${X}", "db.ok"),
            ]
        );
        let message = with_unfilled("not up.".into(), &texts[..1]);
        assert_eq!(message, format!("not up. {}", texts[0]));
        assert_eq!(with_unfilled("not up.".into(), &[]), "not up.");
    }

    fn scratch_with(log: bool) -> (Scratch, PathBuf) {
        let scratch = Scratch::new().expect("scratch");
        std::fs::create_dir_all(scratch.dir().join("build")).expect("build");
        if log {
            std::fs::write(scratch.logs().join("build-a.log"), "x").expect("log");
        }
        let dir = scratch.dir().to_path_buf();
        (scratch, dir)
    }

    /// A project with a JavaScript worker in the compose folder and one in
    /// `workers/other`. The library is in `target`, with a link
    /// `worker-clients` to it, or in `worker-clients`.
    #[cfg(unix)]
    fn library_project(root: &Path, target: Option<&str>) {
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            std::fs::write(path, text).expect("write");
        };
        write(
            "worker-compose.yaml",
            "containers:\n  web:\n    worker: path://.\n  \
             other:\n    worker: path://./workers/other\n",
        );
        let source = "language: javascript\nscripts:\n  start: node w.js\n";
        write("iii.worker.yaml", &format!("name: web\n{source}"));
        write("w.js", "");
        write(
            "cases.json",
            r#"{"cases": [{"function": "web::get", "payload": {}}]}"#,
        );
        write(
            "workers/other/iii.worker.yaml",
            &format!("name: other\n{source}"),
        );
        write("workers/other/w.js", "");
        write(
            "workers/other/cases.json",
            r#"{"cases": [{"function": "other::get", "payload": {}}]}"#,
        );
        write(
            &format!(
                "{}/javascript/package.json",
                target.unwrap_or("worker-clients")
            ),
            "{}",
        );
        if let Some(target) = target {
            std::os::unix::fs::symlink(target, root.join("worker-clients")).expect("a link");
        }
    }

    /// The worker at `path` of [`library_project`], ready for its VM.
    #[cfg(unix)]
    fn source_worker(root: &Path, path: &str) -> Worker {
        let compose = target::load_compose(&root.join("worker-compose.yaml")).expect("compose");
        let checked = target::read_target(path, root, Some(&compose)).expect("target");
        let member = checked.target();
        let folder = member.folder.clone().expect("a folder");
        let mut gate = Gate::of(&folder).expect("a gate");
        let files = gate.walk(&folder, true, None, &mut Vec::new());
        let built = build::Built {
            kind: build::Kind::Source,
            gate,
            files: files.expect("files"),
            root: folder,
            binary: None,
            coverage: None,
            log: root.join("build.log"),
            image: None,
            reads: vec![],
            refused: vec![],
        };
        assert!(checked.library.is_some(), "the library of the project");
        let alias = aliases(&checked, &HashMap::new())
            .expect("aliases")
            .remove(&member.name);
        Worker::built(member, built, checked.library.as_ref(), alias).expect("a worker")
    }

    /// A worker in the compose folder, with the library as a folder or as a
    /// link: its upload has no file of the library, and its VM has the
    /// library at `/work/worker-clients`, where `./worker-clients/javascript`
    /// reads it. A worker in `workers/<w>` has it at `/worker-clients`.
    #[cfg(unix)]
    #[test]
    fn a_worker_in_the_compose_folder_has_the_library_at_its_place() {
        for link in [false, true] {
            let dir = tempfile::tempdir().expect("dir");
            let root = std::fs::canonicalize(dir.path()).expect("canonical");
            library_project(&root, link.then_some("shared/clients"));
            let web = source_worker(&root, ".");
            let names: Vec<&str> = web.files.iter().map(|(_, name)| name.as_str()).collect();
            assert_eq!(
                names,
                [
                    "iii.worker.yaml",
                    "w.js",
                    "worker-compose.yaml",
                    "workers/other/iii.worker.yaml",
                    "workers/other/w.js"
                ],
                "link: {link}"
            );
            assert_eq!(web.library, "/work/worker-clients", "link: {link}");
            let other = source_worker(&root, "workers/other");
            assert_eq!(other.library, "/worker-clients", "link: {link}");
            // npm saves the target of a link: the VM has it there too.
            let (web_alias, other_alias) = if link {
                (Some("/work/shared/clients"), Some("/shared/clients"))
            } else {
                (None, None)
            };
            let place = |worker: &Worker| worker.alias.as_ref().map(|alias| alias.place.clone());
            assert_eq!(place(&web).as_deref(), web_alias, "link: {link}");
            assert_eq!(place(&other).as_deref(), other_alias, "link: {link}");
        }
    }

    /// A lock of npm with the JavaScript library in the folder `library`.
    #[cfg(unix)]
    fn npm_lock(library: &str) -> Value {
        json!({ "lockfileVersion": 3, "packages": {
            format!("{library}/javascript"): { "name": "worker-clients" },
            "node_modules/worker-clients": {
                "resolved": format!("{library}/javascript"), "link": true
            }
        } })
    }

    /// The `package-lock.json` that the VM of `workers/other` gets, for the lock `text` of a new
    /// project. The file of the user does not change.
    #[cfg(unix)]
    fn lock_in_vm(link: Option<&str>, text: &[u8]) -> Vec<u8> {
        let dir = tempfile::tempdir().expect("dir");
        // Two folders down, so that a link can go out of the project.
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        let root = root.join("apps/shop");
        library_project(&root, link);
        let file = root.join("workers/other/package-lock.json");
        std::fs::write(&file, text).expect("write");
        let other = source_worker(&root, "workers/other");
        let archive = other.gate.pack_worker(&other.files, &other.places);
        let bytes = archive.expect("archive").bytes();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
        let found = tar.entries().expect("entries").find_map(|entry| {
            let mut entry = entry.expect("entry");
            let is_lock = entry.path().expect("path").ends_with("package-lock.json");
            is_lock.then(|| {
                let mut text = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut text).expect("read");
                text
            })
        });
        assert!(std::fs::read(&file).expect("read") == text);
        found.expect("the lock")
    }

    /// npm saves in the lock the path from `workers/other` to the library, and looks in the VM for
    /// the path from `/work`.
    #[cfg(unix)]
    #[test]
    fn the_lock_of_npm_has_the_paths_of_the_vm() {
        let shared = Some("shared/clients");
        let out = Some("../../worker-clients");
        for (link, host, guest) in [
            (None, "../../worker-clients", "../worker-clients"),
            (shared, "../../shared/clients", "../shared/clients"),
            (shared, "../../worker-clients", "../worker-clients"),
            // Out of the project: the VM has the target at the place of the library.
            (out, "../../../../worker-clients", "../worker-clients"),
            (out, "../../worker-clients", "../worker-clients"),
        ] {
            let found = lock_in_vm(link, npm_lock(host).to_string().as_bytes());
            let found: Value = serde_json::from_slice(&found).expect("JSON");
            assert_eq!(found, npm_lock(guest), "{link:?} {host}");
        }
    }

    /// In the VM, `..` stops at `/`: there the library of another project, one folder up on the
    /// host, has the name of ours. The host installs the other one, so the check must not pass
    /// with ours.
    #[cfg(unix)]
    #[test]
    fn the_library_of_another_project_keeps_its_path_in_the_lock_of_npm() {
        let shared = Some("shared/clients");
        for (link, other) in [
            (None, "../../../worker-clients"),
            (shared, "../../../worker-clients"),
            (shared, "../../../shared/clients"),
        ] {
            let text = npm_lock(other).to_string();
            let found = lock_in_vm(link, text.as_bytes());
            assert_eq!(String::from_utf8_lossy(&found), text, "{link:?}");
        }
    }

    /// npm reads past the mark that some editors put at the start of a file.
    #[cfg(unix)]
    #[test]
    fn a_lock_of_npm_with_a_byte_order_mark_has_the_paths_of_the_vm() {
        let text = format!("\u{feff}{}", npm_lock("../../worker-clients"));
        let found = lock_in_vm(None, text.as_bytes());
        let found: Value = serde_json::from_slice(&found).expect("JSON");
        assert_eq!(found, npm_lock("../worker-clients"));
    }

    /// The change reads the whole file in memory, so a file that is no real lock goes as it is.
    #[cfg(unix)]
    #[test]
    fn a_lock_of_npm_over_the_limit_goes_as_it_is() {
        let mut text = npm_lock("../../worker-clients").to_string().into_bytes();
        text.resize(16 << 20, b' ');
        assert!(lock_in_vm(None, &text) != text, "at the limit");
        text.push(b' ');
        assert!(lock_in_vm(None, &text) == text, "over the limit");
    }

    /// `worker-clients -> lib`: the alias of `workers/other` is `/lib`, a
    /// folder of the system. The check stops before the builds and the VMs.
    #[cfg(unix)]
    #[test]
    fn a_link_target_on_a_folder_of_the_system_stops_the_check_first() {
        let dir = tempfile::tempdir().expect("dir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        library_project(&root, Some("lib"));
        let compose = target::load_compose(&root.join("worker-compose.yaml")).expect("compose");
        let aliases_of = |path: &str| {
            let checked = target::read_target(path, &root, Some(&compose)).expect("target");
            aliases(&checked, &HashMap::new())
        };
        let error = aliases_of("workers/other").expect_err("refused");
        assert_eq!(error.code(), "FX_BAD_REQUEST");
        assert!(
            error
                .to_string()
                .contains("`other`, so its VM needs the library at /lib too"),
            "{error}"
        );
        // A package is not built from a folder: no alias.
        let checked = target::read_target("workers/other", &root, Some(&compose)).expect("target");
        let packages = HashMap::from([("other".to_string(), root.join("other.bin"))]);
        assert_eq!(
            aliases(&checked, &packages).expect("no alias"),
            HashMap::new()
        );
        // From the compose folder, `lib` is `/work/lib`: free.
        let web = aliases_of(".").expect("aliases");
        assert_eq!(web["web"].place, "/work/lib");
    }

    /// The worker under test reads no `interface.json` in the check: the
    /// file of the last check is not uploaded, and its start has
    /// `III_INTERFACE` empty, last, over what its cases give (compose refuses
    /// the name in `environment`). So
    /// the schemas of its TypeScript types are the ones of the code now. A
    /// dependency gets its file beside its program, and no `III_INTERFACE`.
    #[test]
    fn the_worker_under_test_reads_no_interface_json() {
        let dir = tempfile::tempdir().expect("dir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            std::fs::write(path, text).expect("write");
        };
        write(
            "worker-compose.yaml",
            "containers:\n  web:\n    worker: path://.\n    start_after: [dep]\n  \
             dep:\n    worker: path://./workers/dep\n",
        );
        let source = "language: typescript\nscripts:\n  start: node w.ts\n";
        write("iii.worker.yaml", &format!("name: web\n{source}"));
        write("w.ts", "");
        let old = r#"{"worker": "web", "functions": [{"id": "web::get", "request": {"type": "string"}}]}"#;
        write("interface.json", old);
        write("sub/interface.json", old);
        write(
            "cases.json",
            r#"{"env": {"III_INTERFACE": "/work/sub/interface.json"}, "cases": [{"function": "web::get"}]}"#,
        );
        write(
            "workers/dep/iii.worker.yaml",
            &format!("name: dep\n{source}"),
        );
        write("workers/dep/w.ts", "");
        write(
            "workers/dep/interface.json",
            r#"{"worker": "dep", "functions": []}"#,
        );
        let compose = target::load_compose(&root.join("worker-compose.yaml")).expect("compose");
        let checked = target::read_target(".", &root, Some(&compose)).expect("target");
        let worker_of = |member: &Member| {
            let folder = member.folder.clone().expect("a folder");
            let built = build::Built {
                kind: build::Kind::Source,
                gate: Gate::of(&folder).expect("a gate"),
                files: build::source_files(&folder).expect("files"),
                root: folder,
                binary: None,
                coverage: None,
                log: root.join("build.log"),
                image: None,
                reads: vec![],
                refused: vec![],
            };
            Worker::built(member, built, None, None).expect("a worker")
        };
        let web = worker_of(checked.target());
        let names: Vec<&str> = web.files.iter().map(|(_, name)| name.as_str()).collect();
        assert!(
            !names.iter().any(|name| name.ends_with("interface.json")),
            "{names:?}"
        );
        let measure = vec![("NODE_V8_COVERAGE".to_string(), "/state/cov".to_string())];
        let env = start_env("ws://e".into(), &web, Some((&checked.cases.test, measure)));
        assert_eq!(
            env.last(),
            Some(&("III_INTERFACE".to_string(), String::new()))
        );
        // `env` gives the last value of a name.
        let interface: Vec<&str> = env
            .iter()
            .filter(|(key, _)| key == "III_INTERFACE")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(interface, ["/work/sub/interface.json", ""]);
        assert!(env.contains(&("NODE_V8_COVERAGE".to_string(), "/state/cov".to_string())));

        let dep = checked
            .members
            .iter()
            .find(|member| member.name == "dep")
            .expect("dep");
        let dep = worker_of(dep);
        assert!(
            dep.files.iter().any(|(_, name)| name == "interface.json"),
            "{:?}",
            dep.files
        );
        let env = start_env("ws://e".into(), &dep, None);
        assert!(
            !env.iter().any(|(key, _)| key == "III_INTERFACE"),
            "{env:?}"
        );
    }

    /// The install of a worker that the run needs has an open network too.
    #[cfg(unix)]
    #[test]
    fn the_interface_of_a_worker_of_the_run_that_links_out_of_the_project_is_not_used() {
        let dir = tempfile::tempdir().expect("dir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        for folder in ["repo/.git", "repo/w", "repo/shared"] {
            std::fs::create_dir_all(root.join(folder)).expect("mkdir");
        }
        let write = |name: &str, text: &str| std::fs::write(root.join(name), text).expect("write");
        write("repo/w/w.py", "");
        write("repo/shared/interface.json", "SHARED");
        write("secret", "TOP-SECRET");
        let folder = root.join("repo/w");
        let interface = folder.join("interface.json");
        let member = Member {
            name: "w".into(),
            folder: Some(folder.clone()),
            environment: IndexMap::new(),
            config: Json::Object(Obj::new()),
            needs: Vec::new(),
            run: Run::Binary {
                start: "./w".into(),
                path: folder.join("w"),
            },
            no_start: None,
            interface: Some(interface.clone()),
        };
        let built = || {
            let mut gate = Gate::of(&folder).expect("a gate");
            let files = gate.walk(&folder, true, None, &mut Vec::new());
            Built {
                kind: Kind::Source,
                files: files.expect("files"),
                gate,
                root: folder.clone(),
                binary: None,
                coverage: None,
                log: root.join("build.log"),
                image: None,
                reads: vec![],
                refused: vec![],
            }
        };
        for (target, good) in [
            ("../shared/interface.json", true),
            ("../../secret", false),
            ("../.git/config", false),
        ] {
            write("repo/.git/config", "TOP-SECRET");
            let _ = std::fs::remove_file(&interface);
            std::os::unix::fs::symlink(target, &interface).expect("link");
            match Worker::built(&member, built(), None, None) {
                Ok(worker) => {
                    assert!(good, "{target}");
                    worker.gate.pack(&worker.files).expect("archive");
                }
                Err(error) => {
                    assert!(!good, "{target}: {error}");
                    let text = error.to_string();
                    assert!(text.contains("interface.json of `w`: "), "{text}");
                }
            }
        }
    }

    /// The SDK of Go reads the name of the worker there at its start, for the ids of `iii.Fn`.
    #[cfg(unix)]
    #[test]
    fn a_program_that_can_be_of_go_has_the_manifest_beside_it() {
        let dir = tempfile::tempdir().expect("dir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        for folder in ["w/dist", "build", "package", "root/package/bin"] {
            std::fs::create_dir_all(root.join(folder)).expect("mkdir");
        }
        let write = |name: &str, text: &str| std::fs::write(root.join(name), text).expect("write");
        write("w/iii.worker.yaml", "name: w\n");
        for program in ["w/dist/w", "build/w", "package/w", "root/package/bin/w"] {
            write(program, "ELF");
        }
        let folder = root.join("w");
        let member = Member {
            name: "w".into(),
            folder: Some(folder.clone()),
            environment: IndexMap::new(),
            config: Json::Object(Obj::new()),
            needs: Vec::new(),
            run: Run::Binary {
                start: "./w".into(),
                path: folder.join("dist/w"),
            },
            no_start: None,
            interface: None,
        };
        let names = |worker: Worker| -> Vec<String> {
            worker.gate.pack(&worker.files).expect("an archive");
            worker.files.into_iter().map(|(_, name)| name).collect()
        };
        let of_build = |kind: Kind, program: &str| {
            let program = root.join(program);
            let of_build = program.parent().expect("a folder").to_path_buf();
            let mut gate = Gate::of(&folder).expect("a gate");
            match kind {
                Kind::Binary => gate.pass_named(&program).expect("a program"),
                _ => gate.pass_own(&of_build, &program).expect("a program"),
            }
            let built = Built {
                kind,
                files: vec![program.clone()],
                gate,
                root: of_build,
                binary: Some(program),
                coverage: None,
                log: root.join("build.log"),
                image: None,
                reads: vec![],
                refused: vec![],
            };
            Worker::built(&member, built, None, None).expect("a worker")
        };
        let not_up = |worker: &Worker| with_manifests("not up.".into(), [worker]);
        let both = ["w", "iii.worker.yaml"];
        assert_eq!(names(of_build(Kind::Go, "build/w")), both);
        assert_eq!(names(of_build(Kind::Binary, "w/dist/w")), both);
        // The SDK of Rust has the name from the build.
        assert_eq!(names(of_build(Kind::Rust, "build/w")), ["w"]);
        assert_eq!(not_up(&of_build(Kind::Go, "build/w")), "not up.");
        // A program that does not read it runs with none, as before.
        std::fs::rename(folder.join("iii.worker.yaml"), root.join("shared.yaml")).expect("mv");
        std::os::unix::fs::symlink("../shared.yaml", folder.join("iii.worker.yaml")).expect("link");
        for (kind, program) in [(Kind::Go, "build/w"), (Kind::Binary, "w/dist/w")] {
            let worker = of_build(kind, program);
            let (text, manifest) = (not_up(&worker), folder.join("iii.worker.yaml"));
            let why = format!(
                "not up. No manifest: the check does not use {} of `w`: ",
                manifest.display()
            );
            assert!(text.starts_with(&why), "{text}");
            assert_eq!(names(worker), ["w"]);
        }

        // The nearest one to a prebuilt program, as on the host. A build is in no folder of the worker.
        let near = folder.join("dist/iii.worker.yaml");
        write("w/dist/iii.worker.yaml", "name: inner\n");
        std::os::unix::fs::symlink("dist/w", folder.join("link")).expect("link");
        std::fs::remove_file(folder.join("iii.worker.yaml")).expect("rm");
        write("w/iii.worker.yaml", "name: w\n");
        let manifest = |worker: Worker| worker.files.last().expect("a file").0.clone();
        assert_eq!(manifest(of_build(Kind::Binary, "w/dist/w")), near);
        assert_eq!(manifest(of_build(Kind::Binary, "w/link")), near);
        assert_eq!(
            manifest(of_build(Kind::Go, "build/w")),
            folder.join("iii.worker.yaml")
        );
        // A refused one gives no other name to the worker.
        std::fs::remove_file(&near).expect("rm");
        std::os::unix::fs::symlink("../../shared.yaml", &near).expect("link");
        let worker = of_build(Kind::Binary, "w/dist/w");
        assert!(not_up(&worker).contains(&near.display().to_string()));
        assert_eq!(names(worker), ["w"]);

        let package =
            |program: &str| names(Worker::package(&member, &root.join(program)).expect("a worker"));
        assert_eq!(package("package/w"), ["w"]);
        write("package/iii.worker.yaml", "name: w\n");
        assert_eq!(package("package/w"), both);
        // The SDK looks above the folder of the program too, but the VM has files of the package only.
        write("root/iii.worker.yaml", "name: other\n");
        write("root/package/.iii-compose-integrity.json", "{}");
        assert_eq!(package("root/package/bin/w"), ["w"]);
        write("root/package/iii.worker.yaml", "name: w\n");
        assert_eq!(package("root/package/bin/w"), both);
        std::fs::remove_file(root.join("root/package/iii.worker.yaml")).expect("rm");
        let link = root.join("root/package/iii.worker.yaml");
        std::os::unix::fs::symlink("../iii.worker.yaml", link).expect("link");
        let program = root.join("root/package/bin/w");
        let worker = Worker::package(&member, &program).expect("a worker");
        assert!(not_up(&worker).contains("iii.worker.yaml of `w`: "));
        assert_eq!(names(worker), ["w"]);
    }

    #[test]
    fn a_case_function_of_a_later_worker_is_not_waited_for_at_the_turn_of_the_target() {
        let ids = |list: &[&str]| list.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let cases = ids(&["target::get", "source::emit", "sourcex::emit", "dep::get"]);
        assert_eq!(
            cases_at_its_turn(&cases, &["source"]),
            ids(&["target::get", "sourcex::emit", "dep::get"])
        );
        assert_eq!(cases_at_its_turn(&cases, &[]), cases);
        assert!(cases_at_its_turn(&ids(&["source::emit"]), &["source"]).is_empty());
    }

    #[test]
    fn hosted_catalog_check_rejects_an_invalid_detail() {
        assert!(is_hosted("w::f", Ok(json!({"description":"d"}))).unwrap());
        let error = is_hosted("w::f", Ok(Value::Null)).unwrap_err();
        assert_eq!(error.code(), "FX_ENGINE_FAILED");
        assert!(error.to_string().contains("`w::f`"));
    }

    #[test]
    fn a_bound_comes_only_from_the_exact_public_catalog_detail() {
        let exact = json!({
            "function_id":"w::f", "namespace":"chosen", "worker_name":"w",
            "description":"d", "bound_owner_id":"owned", "bound":{"grade":"declared", "effects":{"connects":"all"}}
        });
        let publication = |detail| publication_detail("w::f", "chosen", "w", Some("owned"), detail);
        let public = publication(exact.clone()).unwrap();
        assert_eq!(public.get("bound"), Some(&Json::from(&exact["bound"])));
        for (field, wrong) in [
            ("function_id", json!("w::g")),
            ("namespace", json!("default")),
            ("worker_name", json!("other")),
            ("private", json!("false")),
            ("bound", Value::Null),
            ("bound_owner_id", json!("replacement")),
            ("bound_owner_id", Value::Null),
        ] {
            let mut detail = exact.clone();
            detail[field] = wrong;
            assert!(publication(detail).is_err(), "accepted invalid {field}");
        }
        assert!(publication_detail("w::f", "chosen", "w", None, exact.clone()).is_err());
        let mut private = exact;
        private["private"] = json!(true);
        let private = publication(private).unwrap();
        assert!(private.get("bound").is_none());
        assert_eq!(private.get("description"), Some(&Json::from("d")));
    }

    #[test]
    fn a_build_request_has_the_features_and_the_tags_of_the_manifest() {
        let folder = tempfile::tempdir().expect("a temp folder");
        let manifest = folder.path().join("iii.worker.yaml");
        std::fs::write(
            &manifest,
            "name: g\nlanguage: go\nbuild:\n  tags: [netgo, fx]\n",
        )
        .expect("write");
        let request = build_request("g", folder.path().to_path_buf(), true).expect("a request");
        assert_eq!(
            (request.language.as_deref(), request.tags, request.coverage),
            (
                Some("go"),
                vec!["netgo".to_string(), "fx".to_string()],
                true
            )
        );
        std::fs::write(
            &manifest,
            "name: r\nlanguage: rust\nbuild:\n  features: [a]\n",
        )
        .expect("write");
        let request = build_request("r", folder.path().to_path_buf(), false).expect("a request");
        assert_eq!(request.features, ["a"]);
        // No build block: no flag.
        std::fs::write(&manifest, "name: r\nlanguage: rust\n").expect("write");
        let request = build_request("r", folder.path().to_path_buf(), false).expect("a request");
        assert!(request.features.is_empty() && request.tags.is_empty());
    }

    #[test]
    fn a_function_the_engine_has_and_no_worker_registered_is_hosted() {
        let remote = |code: &str| iii_sdk::Error::Remote {
            code: code.into(),
            message: "m".into(),
            stacktrace: None,
            details: None,
        };
        assert!(is_hosted("configuration::get", Ok(json!({"worker_name": "engine"}))).expect("ok"));
        assert!(!is_hosted("billing::pay", Err(remote("NOT_FOUND"))).expect("ok"));
        // Any other answer: the check cannot tell, and fails.
        for reply in [Err(remote("TIMEOUT")), Ok(json!(null))] {
            let error = is_hosted("a::b", reply).expect_err("an error");
            assert_eq!(error.code(), "FX_ENGINE_FAILED");
        }
    }

    #[test]
    fn a_failed_check_keeps_only_its_logs() {
        let (mut scratch, dir) = scratch_with(true);
        scratch.failed();
        drop(scratch);
        assert!(dir.join("logs/build-a.log").is_file());
        assert!(!dir.join("build").exists());
        std::fs::remove_dir_all(&dir).expect("clean");
    }

    #[test]
    fn any_other_end_removes_the_folder() {
        // Success, cancel or panic.
        let (scratch, dir) = scratch_with(true);
        drop(scratch);
        assert!(!dir.exists());
        // A failure with no log.
        let (mut scratch, dir) = scratch_with(false);
        scratch.failed();
        drop(scratch);
        assert!(!dir.exists());
    }

    #[test]
    fn the_build_of_the_target_that_reads_a_file_out_of_source_is_an_error() {
        let dir = tempfile::tempdir().expect("dir");
        let folder = std::fs::canonicalize(dir.path()).expect("canonical");
        let write = |name: &str, text: &str| std::fs::write(folder.join(name), text).expect(name);
        write("Cargo.toml", "[package]\nname = \"w\"\n");
        write("main.rs", "");
        write("a.md", "");
        let host = Host {
            guest: build::Arch::X86_64,
        };
        let request = Request {
            name: "w".into(),
            folder: folder.clone(),
            language: Some("rust".into()),
            deploy: Some("binary".into()),
            bin: Some("w".into()),
            ..Request::default()
        };
        let job = Job::new(host, request, &folder.join("check")).expect("a job");
        let built = |reads: &[&str]| {
            let built = Built {
                kind: Kind::Rust,
                root: folder.clone(),
                files: vec![],
                binary: None,
                coverage: None,
                log: folder.join("log"),
                image: None,
                reads: reads.iter().map(PathBuf::from).collect(),
                gate: Default::default(),
                refused: vec![],
            };
            HashMap::from([("w".to_string(), built)])
        };
        let (source, _) = crate::fx::source::source_of(&folder).expect("source");
        let jobs = [job];
        let faults = |name: &str, reads: &[&str]| {
            build_faults(name, &folder, &jobs, &built(reads), &source).expect("faults")
        };
        assert!(faults("w", &["main.rs"]).is_empty());
        let found = faults("w", &["main.rs", "a.md"]);
        assert!(found[0].contains("stale: a.md. Give"), "{found:?}");
        // A file that the upload leaves out: also when the build does not read it.
        let mut left_out = jobs.clone();
        left_out[0].refused = vec![super::super::includes::Refused {
            literal: "../.env".into(),
            path: folder.parent().expect("a parent").join(".env"),
            why: "`.env` is a name that the upload leaves out".into(),
            error: true,
        }];
        let found =
            build_faults("w", &folder, &left_out, &built(&["main.rs"]), &source).expect("faults");
        assert_eq!(
            found,
            [
                "a `#[path]`, a Cargo.toml, or a link names a file that the upload leaves \
              out: ../.env (`.env` is a name that the upload leaves out)."
            ]
        );
        // Another worker of the run: its `source` is not of this check.
        assert!(faults("other", &["a.md"]).is_empty());
        // An async-trait that the build does not know, in a worker that uses it.
        let log = |version: &str| format!("   Compiling syn\n{NO_COUNTS}{version}\n");
        assert_eq!(no_counts(&jobs[0], &log("0.1.93")), None);
        write(
            "main.rs",
            "#[async_trait::async_trait]\nimpl Keep for () {}\n",
        );
        let found = no_counts(&jobs[0], &log("0.1.93")).expect("a warning");
        assert!(
            found.starts_with("this version of async-trait (0.1.93) gives no counts: "),
            "{found}"
        );
        let two = [log("0.1.94"), log("0.1.93"), log("0.1.94")].concat();
        let found = no_counts(&jobs[0], &two).expect("a warning");
        assert!(found.contains(" (0.1.93, 0.1.94) "), "{found}");
        assert_eq!(no_counts(&jobs[0], &log("of a worker")), None);
        assert_eq!(
            no_counts(&jobs[0], "   Compiling async-trait v0.1.93\n"),
            None
        );
        // JavaScript, Python and Go: a link of the folder.
        let mut web = built(&[]);
        web.get_mut("w").expect("a build").refused = vec![super::super::includes::Refused {
            literal: "data".into(),
            path: folder.parent().expect("a parent").join("far"),
            why: "it is out of the repository".into(),
            error: true,
        }];
        let found = build_faults("w", &folder, &[], &web, &source).expect("faults");
        assert_eq!(
            found,
            [
                "a link goes to a place that the upload leaves out: data -> ../far \
              (it is out of the repository)."
            ]
        );
    }
}
