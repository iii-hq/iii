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
//!           With `fixtures`, the VM of the test databases starts meanwhile
//! VMs       create each; upload (and worker-clients/ at /worker-clients), then
//!           install, all at once (network open)
//! start     one at a time, in the order of the run (network observed);
//!           the start step of the target at its turn
//! cases     run::check, over this Driver
//! cleanup   stop the VMs, the adapter, the engine (always: the stack's guard)
//! ```

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use iii_fx_coverage::Tool;
use iii_sandbox_contract::{
    ConfigReference, NetworkMode, config_references, referenced_names, shown_config_names,
    shown_config_path,
};
use indexmap::IndexMap;
use serde_json::{Value, json};

use super::boundary::{self, Chosen, HostProbe, SandboxChoice};
use super::build::{self, Built, Host, Kind, ProjectLibrary, Request};
use super::builder::{self, Job};
use super::clients::{self, Alias, Library};
use super::env;
use super::error::FxError;
use super::gate::{Gate, Payload};
use super::json::{Json, Obj, py_str};
use super::list::Checked;
use super::mocks::{FunctionMocks, Mocks, file_mocks};
use super::places::{Given, over};
use super::postgres::server::{self, Databases};
use super::refusals::Refusals;
use super::report::Progress;
use super::run::{
    self, DbSeen, Driver, NO_ANSWER, Run as CaseRun, RunError, Started, Step, publication_detail,
    recorded_identity,
};
use super::source::{links_not_uploaded, not_uploaded, unlisted};
use super::stack::{
    self, CallsReader, IMAGES, Options, RecordedCall, Sandbox, Stack, WORKER_UP, calls_of,
    set_mocks,
};
use super::target::{self, BINARY_IMAGE, Member, Run, Target};
use super::vm::{Measure, STATE, Size, Vm};
use crate::spawn::INTERFACE_ENV;
use crate::vm_call::WORKER_CLIENTS_GUEST_PATH;

/// The env var with the `HOME` of the adapter: where it keeps its images.
/// Default: the daemon's own.
pub const SANDBOX_HOME_ENV: &str = "III_FX_SANDBOX_HOME";

/// One case call, as the demo.
const CALL: Duration = Duration::from_secs(20);
/// After the start of a worker, as the demo.
const SETTLE: Duration = Duration::from_millis(600);
/// The most time that a worker with no connection has to come back, at the end of the run.
const BACK: Duration = Duration::from_secs(5);
/// An observer runs after the call, and nobody waits for it.
const OBSERVER: Duration = Duration::from_millis(500);
/// How long the work of a function after its answer has, when no case comes any more.
const AFTER: Duration = Duration::from_secs(1);
const SHORT: Duration = Duration::from_secs(10);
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
    let (target, mut plan) = tokio::task::spawn_blocking(move || {
        let reads = target.reads(&interfaces)?;
        let mut plan = target.plan(&reads, &interfaces)?;
        plan.files = files;
        plan.warnings.extend(unread);
        plan.warnings.extend(adapter);
        Ok::<_, FxError>((target, plan))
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
            if !plan.warnings.contains(&warning) {
                plan.warnings.push(warning);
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
    let mut images: BTreeMap<String, String> = builder::images(&jobs)
        .iter()
        .map(|image| (image.key(), image.reference()))
        .collect();
    let fixtures = &target.cases.fixtures;
    if !fixtures.is_empty() {
        images.insert(server::IMAGE_KEY.into(), server::IMAGE.into());
    }

    progress.phase("starting the engine of the check").await;
    let mut options = match &settings.iii {
        Some(iii) => Options::with_binary(iii),
        None => Options::new()?,
    };
    options.temp_root = scratch.dir().to_path_buf();
    options.engine_references = references(&target.members);
    let mut stack = Stack::start(&options).await?;
    progress.phase("starting the sandbox").await;
    let mut chosen = None;
    let ready = match start_sandbox(&mut stack, &cache, images, sandbox).await {
        Ok(boundary) => {
            progress
                .phase(format!(
                    "boundary: {} ({})",
                    boundary.boundary.as_str(),
                    boundary.why
                ))
                .await;
            chosen = Some(boundary);
            let built = build_all(&stack, host, &on_host, &jobs, scratch.dir(), progress);
            let databases = Databases::start(&stack, fixtures, progress);
            let started = tokio::try_join!(built, databases).and_then(|(built, databases)| {
                let source = plan.source.clone().unwrap_or_default();
                let folder = target.target().folder.clone().unwrap_or_default();
                plan.faults = build_faults(&target.name, &folder, &jobs, &built, &source)?;
                plan.warnings.extend(build_warnings(&target, &jobs, &built));
                Ok((built, databases))
            });
            match started {
                Ok((built, databases)) => ready(&target, &binaries, built, aliases, scratch.dir())
                    .await
                    .map(|ready| (ready, databases)),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    };
    let ((workers, measure, mocks), databases) = match ready {
        Ok(ready) => ready,
        Err(error) => {
            save_logs(&stack, &[], &scratch.logs()).await;
            let error = noted(error, &scratch.logs());
            stack.close().await;
            return Err(error);
        }
    };
    let mut live = Live::new(stack, &target, workers, measure, mocks, progress.clone());
    live.databases = databases;
    let result = match run::check(&plan, &mut live).await {
        Ok(checked) => {
            let left_out = live.measure.take().map(|measure| measure.warnings);
            let mut warnings = std::mem::take(&mut live.unfilled);
            warnings.extend(left_out.unwrap_or_default());
            Ok(finished(checked, warnings, chosen))
        }
        Err(error) => {
            save_logs(&live.stack, &live.vms, &scratch.logs()).await;
            Err(noted(error.into(), &scratch.logs()))
        }
    };
    live.stop().await;
    live.stack.close().await;
    result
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
fn references_in(config: &Json) -> Vec<ConfigReference> {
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

/// The links and the files that the upload of each other worker of the run leaves out.
fn build_warnings(target: &Target, jobs: &[Job], built: &BuiltWorkers) -> Vec<String> {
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
    texts.collect()
}

/// The workers of the run in their order, the coverage of the target, and the
/// listeners of the mocks.
async fn ready(
    target: &Target,
    binaries: &HashMap<String, PathBuf>,
    mut built: BuiltWorkers,
    mut aliases: HashMap<String, Alias>,
    temp: &Path,
) -> Result<(Vec<Worker>, Option<Measure>, Mocks), FxError> {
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
                let alias = aliases.remove(&member.name);
                Worker::built(member, built, target.library.as_ref(), alias)?
            }
        };
        workers.push(worker);
    }
    let mocks = Mocks::start(target.cases.destinations.clone())
        .await
        .map_err(|error| FxError::EngineFailed {
            message: format!("the listeners of the mocks: {error}"),
            log: None,
        })?;
    let measure = match &coverage {
        Some(coverage) => Some(Measure::new(coverage, &temp.join("coverage")).await?),
        None => None,
    };
    Ok((workers, measure, mocks))
}

/// The end of each worker's log, and the logs of the engine and of the
/// adapter, in `logs`: the stack removes its own folder.
async fn save_logs(stack: &Stack, vms: &[Vm], logs: &Path) {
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
    /// Where its VM has the library (see [`clients::guest_place`]).
    library: String,
    /// The second place of a linked library (see [`clients::alias_of`]).
    alias: Option<Alias>,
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
        Ok(Worker {
            name: member.name.clone(),
            image: BINARY_IMAGE.to_string(),
            files: vec![(binary.to_path_buf(), name.clone())],
            gate,
            left_out: None,
            library: WORKER_CLIENTS_GUEST_PATH.to_string(),
            alias: None,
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
        let (install, start) = match &member.run {
            Run::Source { install, start, .. } => (install.clone(), start.clone()),
            Run::Build { start, .. } | Run::Binary { start, .. } => (String::new(), start.clone()),
            Run::Package { .. } => (String::new(), String::new()),
        };
        let library = match (library, &member.folder) {
            (Some(library), Some(folder)) => clients::guest_place(library, folder),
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
            gate,
            library,
            alias,
            install,
            start,
            environment: member.environment.clone(),
            config: member.config.clone(),
        })
    }
}

/// A file of `member` that the gate refuses.
fn not_used(member: &Member, file: &Path, why: &str) -> FxError {
    let (name, file) = (&member.name, file.display());
    FxError::bad(format!("the check does not use {file} of `{name}`: {why}."))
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
    databases: Databases,
    calls: CallsReader,
    /// Calls read and not yet given to a step.
    pending: Vec<RecordedCall>,
    function_mocks: FunctionMocks,
    /// The function ids of the cases: the target is up when it has them.
    case_ids: Vec<String>,
    test: Given,
    progress: Progress,
    runs: usize,
    /// The library `worker-clients` of the project: each VM gets it.
    library: Option<Library>,
    /// The names that the engine gets for the compose file ([`references`]).
    references: BTreeSet<String>,
    /// Why a worker of the run gets no configuration ([`unfilled`]).
    unfilled: Vec<String>,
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
        for case in &target.cases.cases {
            if !case_ids.contains(&case.function) {
                case_ids.push(case.function.clone());
            }
        }
        Live {
            stack,
            target: target.name.clone(),
            at,
            workers,
            vms: Vec::new(),
            measure,
            mocks,
            databases: Databases::default(),
            calls: CallsReader::new(),
            pending: Vec::new(),
            function_mocks: FunctionMocks::default(),
            case_ids,
            test: target.cases.test.clone(),
            progress,
            runs: 0,
            library: target.library.clone(),
            references: references(&target.members),
            unfilled: Vec::new(),
        }
    }

    async fn start_all(&mut self) -> Result<Started, FxError> {
        let stack = &self.stack;
        let progress = &self.progress;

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
            let (gate, files) = (worker.gate.clone(), worker.files.clone());
            let bytes = tokio::task::spawn_blocking(move || gate.pack(&files))
                .await
                .map_err(|error| FxError::bad(format!("the archive stopped: {error}")))?
                .map_err(|error| {
                    FxError::bad(format!("the files of `{}`: {error}", worker.name))
                })?;
            archives.push(bytes);
        }
        let library = match &self.library {
            Some(library) => Some(library_archive(library.clone()).await?),
            None => None,
        };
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

        progress.phase("installing, with the network open").await;
        let measure = self.measure.as_ref();
        let at = self.at;
        futures::future::try_join_all(self.vms.iter().zip(&self.workers).enumerate().map(
            |(index, (vm, worker))| async move {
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
            },
        ))
        .await?;
        // What the install did is not the worker's.
        let target = &mut self.vms[self.at];
        target.flows(stack).await?;
        target.files(stack).await?;
        if is_python(self.measure.as_ref().map(|measure| measure.tool)) {
            target.leave_out_python_caches(stack).await?;
        }

        progress
            .phase("starting the workers: from here each connection is recorded")
            .await;
        let port = stack.guest_port();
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
            let env = start_env(self.vms[index].engine_url(port), worker, target);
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
            starts.push((env, entry, config, token));
        }
        let mut started = None;
        for (index, (env, entry, config, token)) in starts.into_iter().enumerate() {
            let worker = &self.workers[index];
            let is_target = index == self.at;
            let vm = &self.vms[index];
            progress.working(&worker.name, "starting").await;
            // Only the worker under test reaches its test databases.
            let forwards = if is_target {
                self.databases.forwards()
            } else {
                Vec::new()
            };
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
            vm.start(stack, &env, &token, &worker.start).await?;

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
                        message: with_unfilled(message, &self.unfilled),
                        tail: vm.log_tail(stack).await,
                        refused,
                    });
                }
                Err(error) => return Err(error),
            }
            tokio::time::sleep(SETTLE).await;
            progress.done(&name, "ready").await;
            if !is_target {
                continue;
            }

            // What the target did at its start.
            let vm = &mut self.vms[index];
            let flows = vm.flows(stack).await?;
            let files = vm.files(stack).await?;
            self.pending.extend(self.calls.read(stack.client()).await?);
            let calls = std::mem::take(&mut self.pending);
            let parts = calls_of(
                &self.target,
                &calls,
                |id| self.calls.is_worker_function(id),
                &FunctionMocks::default(),
            );
            let snapshot = match &mut self.measure {
                Some(measure) => Some(measure.snapshot(vm, stack, "the start").await?),
                None => None,
            };
            let databases = self.databases.step().await?;
            // The target can go on with its start: the first case has it.
            self.databases.open();
            started = Some(Started {
                mine: self.calls.functions_of(&self.target),
                step: Step {
                    found: flows.found,
                    dns_only: flows.dns_only,
                    files,
                    calls: parts.calls,
                    not_own: parts.not_own,
                    delivered: parts.delivered,
                    called_by: parts.called_by,
                    engine: parts.engine,
                    snapshot,
                    databases,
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
                    message: with_unfilled(message, &self.unfilled),
                    tail: self.vms[self.at].log_tail(stack).await,
                    refused,
                });
            }
            Err(error) => return Err(error),
        }
        // The target can register more while later workers start.
        started.mine = self.calls.functions_of(&self.target);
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
        let given: &[_] = if run.with_mocks { &run.case.mocks } else { &[] };
        self.mocks.give(given);
        self.databases.open();
        // A test database is not a mock: it is there in both runs of a case.
        let mut forwards = self.mocks.forwards();
        forwards.extend(self.databases.forwards());
        let vm = &mut self.vms[self.at];
        vm.policy(
            stack,
            NetworkMode::Observe,
            vec![stack.guest_port()],
            forwards,
        )
        .await?;
        self.function_mocks = self.mocks.function_mocks();
        set_mocks(stack.client(), &self.function_mocks).await?;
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

        let payload = match &run.case.payload {
            Some(payload) => serde_json::to_value(payload).unwrap_or(Value::Null),
            None => json!({}),
        };
        // What an earlier function still did is not of this case.
        self.pending.extend(self.calls.read(stack.client()).await?);
        self.calls.during(Some(run.function));
        let answer = stack.call(run.function, payload, CALL).await;
        let (ok, error) = (
            answer.is_ok(),
            answer.err().map(|e| stack.hide(code_of(&e))),
        );
        self.pending.extend(self.calls.read(stack.client()).await?);
        // Not from the answer: a worker can answer `FORBIDDEN` too.
        let refused = self.calls.unrouted();
        if run.observed || self.calls.sends(&self.target) {
            tokio::time::sleep(OBSERVER).await;
            self.pending.extend(self.calls.read(stack.client()).await?);
        }
        self.calls.during(None);
        let calls = std::mem::take(&mut self.pending);
        let parts = calls_of(
            &self.target,
            &calls,
            |id| self.calls.is_worker_function(id),
            &self.function_mocks,
        );
        let flows = vm.flows(stack).await?;
        let taken = self.mocks.taken();
        let databases = self.databases.step().await?;
        let files = vm.files(stack).await?;
        let snapshot = match &mut self.measure {
            Some(measure) => {
                let step = format!("{}, case `{}`", run.function, run.case.name);
                Some(measure.snapshot(vm, stack, &step).await?)
            }
            None => None,
        };
        if run.with_mocks && !files_of_test.is_empty() {
            // The files of the test end with their run: the next case does not read them.
            for mock in &files_of_test {
                vm.remove_file(stack, &mock.path).await?;
            }
            vm.files(stack).await?;
        }
        let used: BTreeSet<usize> = taken.used.into_iter().chain(parts.used).collect();
        Ok(Step {
            ok,
            error,
            found: flows.found,
            dns_only: flows.dns_only,
            files,
            requests: taken.requests,
            calls: parts.calls,
            not_own: parts.not_own,
            delivered: parts.delivered,
            called_by: parts.called_by,
            refused,
            mocked: parts.mocked,
            used: used.into_iter().collect(),
            snapshot,
            engine: parts.engine,
            databases,
        })
    }

    /// After the last case: the statements that waited since its end, and what comes soon after.
    async fn databases_left(&mut self) -> Result<Vec<DbSeen>, FxError> {
        if self.databases.forwards().is_empty() {
            return Ok(Vec::new());
        }
        self.databases.open();
        tokio::time::sleep(AFTER).await;
        self.databases.step().await
    }

    async fn clear(&mut self) -> Result<(), FxError> {
        let stack = &self.stack;
        self.mocks.give(&[]);
        self.vms[self.at]
            .policy(
                stack,
                NetworkMode::Observe,
                vec![stack.guest_port()],
                self.databases.forwards(),
            )
            .await?;
        self.function_mocks = FunctionMocks::default();
        set_mocks(stack.client(), &self.function_mocks).await
    }

    async fn stop(&mut self) {
        self.progress.phase("stopping the VMs").await;
        let stack = &self.stack;
        let workers = futures::future::join_all(self.vms.iter().map(|vm| vm.stop(stack)));
        tokio::join!(workers, self.databases.stop(stack));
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
            &FunctionMocks::default(),
        );
        Step {
            calls: parts.calls,
            not_own: parts.not_own,
            called_by: parts.called_by,
            engine: parts.engine,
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

    fn refusals(&mut self) -> Refusals {
        self.calls.undecided();
        Refusals {
            gone: self.calls.is_gone(&self.target),
            ..self.calls.refusals().clone()
        }
    }
}

/// How a case failed: the code of the error only.
fn code_of(error: &iii_sdk::Error) -> String {
    let is_code = |code: &&str| {
        let plain = |c: char| c.is_ascii_alphanumeric() || "_-.:".contains(c);
        (1..=40).contains(&code.len()) && code.chars().all(plain)
    };
    match error {
        // Not by its code: a worker can answer `TIMEOUT` too.
        iii_sdk::Error::Timeout => NO_ANSWER.into(),
        _ => match error.code().filter(is_code) {
            Some(code) => format!("the error `{code}`"),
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

    /// The text of an error can have a secret, and a worker can put any text in its code.
    #[test]
    fn a_failed_case_shows_only_the_code_of_its_error() {
        let remote = |code: &str| iii_sdk::Error::Remote {
            code: code.into(),
            message: "TOP-SECRET".into(),
            stacktrace: None,
            details: None,
        };
        assert_eq!(code_of(&remote("NOT_FOUND")), "the error `NOT_FOUND`");
        for code in ["TOP SECRET", "", &"a".repeat(41)] {
            assert_eq!(code_of(&remote(code)), "an error");
        }
        assert_eq!(code_of(&remote("TIMEOUT")), "the error `TIMEOUT`");
        assert_eq!(code_of(&iii_sdk::Error::Timeout), NO_ANSWER);
        assert_eq!(NO_ANSWER, format!("no answer in {} s", CALL.as_secs()));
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
            let compose = target::load_compose(&root.join("worker-compose.yaml")).expect("compose");
            let worker = |path: &str| {
                let checked = target::read_target(path, &root, Some(&compose)).expect("target");
                let member = checked.target();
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
                assert!(checked.library.is_some(), "the library of the project");
                let alias = aliases(&checked, &HashMap::new())
                    .expect("aliases")
                    .remove(&member.name);
                Worker::built(member, built, checked.library.as_ref(), alias).expect("a worker")
            };
            let web = worker(".");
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
            let other = worker("workers/other");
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
