// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The daemon: one engine connection, many projects.
//!
//! Two addresses, and they answer different questions. `--namespace` is the daemon —
//! the namespace it serves `compose::*` in, and how an operator reaches this
//! machine rather than a neighbour. `file=` is the project: a daemon holds as
//! many as it is given, and the compose file is the only thing that names one.
//!
//! The worker name stays `compose` on every machine, so the lease the engine
//! arbitrates is `(namespace, compose)`. Two daemons with different namespaces
//! coexist; two claiming one namespace cannot, and the loser is told
//! immediately rather than left holding projects nobody can address.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::sync::{Mutex, OnceCell};

use crate::{
    config::{ComposeFile, EngineSpec},
    engine::EngineClient,
    error::{ComposeError, Result},
    lifecycle::{OpResult, OpStatus},
    logs::{LogCursor, LogStream, LogsOutcome},
    project::Project,
    spawn::canonical_compose_file,
};

fn version_message(phase: &str, from: Option<&str>, to: &str) -> String {
    match from {
        Some(from) => format!("{phase} {from} → {to}"),
        None => format!("{phase} to {to}"),
    }
}

const UNCHANGED_NOT_READY: &str = "Package unchanged, but not ready after restart";

/// Whether a worker restarted by an update came back ready.
fn restarted_ready(up: &OpResult, worker: &str) -> bool {
    up.containers.iter().any(|result| {
        result.container == worker
            && result.state == crate::state::ChildStatus::Ready
            && result.error.is_none()
    })
}

/// Settles every requested worker after the restart an update performed.
/// Changed packages end as updated or failed. Unchanged ones end as unchanged
/// only when they came back ready, so a failure is never reported as a no-op.
pub(crate) async fn finish_updated_workers(
    path: &Path,
    operation_id: &str,
    requested: &[String],
    versions: &BTreeMap<String, (Option<String>, String)>,
    up: &OpResult,
) {
    for (worker, (from, to)) in versions {
        let healthy = restarted_ready(up, worker);
        let detail = version_message(
            if healthy { "Updated" } else { "Update failed" },
            from.as_deref(),
            to,
        );
        if healthy {
            crate::report::update_status(path, operation_id, worker, &detail, true);
        } else {
            crate::report::update_failed(path, operation_id, worker, &detail);
        }
        if let Some(operation) = crate::operation::active(operation_id) {
            operation
                .emit(
                    Some(worker),
                    if healthy { "updated" } else { "failed" },
                    detail,
                )
                .await;
        }
    }
    let (ready, not_ready): (Vec<String>, Vec<String>) = requested
        .iter()
        .filter(|worker| !versions.contains_key(*worker))
        .cloned()
        .partition(|worker| restarted_ready(up, worker));
    report_unchanged(path, operation_id, &ready, "Package unchanged").await;
    for worker in &not_ready {
        crate::report::update_failed(path, operation_id, worker, UNCHANGED_NOT_READY);
        if let Some(operation) = crate::operation::active(operation_id) {
            operation
                .emit(Some(worker), "failed", UNCHANGED_NOT_READY)
                .await;
        }
    }
}

const UP_TO_DATE: &str = "Everything already up to date.";
/// What a staged update's moving rows read: prepared for the engine update,
/// which writes, restarts and reports them.
const PREPARED: &str = "Prepared";

/// Reports requested workers that an update leaves unchanged, on the terminal
/// and to operation subscribers, so every exit of an update ends each worker
/// the same way.
async fn report_unchanged(path: &Path, operation_id: &str, workers: &[String], detail: &str) {
    for worker in workers {
        crate::report::update_status(path, operation_id, worker, detail, true);
        if let Some(operation) = crate::operation::active(operation_id) {
            operation.emit(Some(worker), "unchanged", detail).await;
        }
    }
}

/// Settles the terminal rows one update call opened, however it ends.
///
/// It owns rows only once [`UpdateOverlayGuard::begin`] opened them. Until
/// then it settles nothing, so a call still waiting for the project's
/// mutation lock cannot touch the rows of another call that runs under the
/// same operation id.
pub(crate) struct UpdateOverlayGuard {
    project: PathBuf,
    operation: String,
    opened: bool,
}

/// Who prints the cause of a failed update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// The update's own rows: on the row, or once beside them when shared.
    Print,
    /// The caller, on a line of its own; the rows only read as failed.
    Elsewhere,
}

impl UpdateOverlayGuard {
    pub(crate) fn new(project: &Path, operation: &str) -> Self {
        Self {
            project: project
                .canonicalize()
                .unwrap_or_else(|_| project.to_path_buf()),
            operation: operation.to_string(),
            opened: false,
        }
    }

    /// Opens this call's rows, one per worker; from here the guard settles them.
    fn begin(&mut self, workers: &[String]) {
        crate::report::update_begin(&self.project, &self.operation, workers);
        self.opened = true;
    }

    /// Reports how the update ended, then drops the guard. A failure settles
    /// every unfinished row as failed first, so none is ever shown cancelled
    /// on its way to failed. Dropping without settling (the update's future
    /// was dropped) still cancels them.
    ///
    /// A cancelled staging is no failure: the engine update ends cancelled,
    /// so its rows are left for the drop to cancel too.
    fn settle<T>(self, result: &Result<T>, cause: Cause) {
        if !self.opened {
            return;
        }
        if let Err(error) = result {
            match cause {
                Cause::Elsewhere if matches!(error, ComposeError::OperationCancelled { .. }) => {}
                Cause::Print => crate::report::update_operation_failed(
                    &self.project,
                    &self.operation,
                    &error.to_string(),
                ),
                Cause::Elsewhere => {
                    crate::report::update_operation_failed_quietly(&self.project, &self.operation)
                }
            }
        }
    }
}

impl Drop for UpdateOverlayGuard {
    fn drop(&mut self) {
        if !self.opened {
            return;
        }
        crate::report::update_finish(&self.project, &self.operation);
    }
}

/// How often the supervisor checks whether a ready child is still alive.
/// Fast enough that a crash is reported while the operator is still watching,
/// slow enough that an idle daemon costs nothing.
const SUPERVISION_INTERVAL: Duration = Duration::from_millis(250);
/// How many times `add_configured` redoes its unlocked plan because the file
/// changed before it took the mutation lock. Beyond this it fails with
/// `AddPlanStale` rather than edit from a plan made against another file.
const ADD_REPLAN_LIMIT: u32 = 2;

struct AddPlan {
    snapshot: String,
    wanted: Vec<crate::edit::NewContainer>,
    aliases: Vec<crate::dependencies::Alias>,
    selected_versions: BTreeMap<String, String>,
    selections: BTreeMap<String, crate::registry::Selection>,
    resolved_graphs: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Debug, Clone)]
pub enum EnginePolicy {
    Managed {
        owner: PathBuf,
        spec: EngineSpec,
    },
    External,
    /// An external engine selected while the invocation file still contains
    /// `engine:`. `expected` is tracked when that section supplied the URL;
    /// `None` means an explicit CLI URL overrides the section entirely.
    ExternalFile {
        owner: PathBuf,
        expected: Option<EngineSpec>,
    },
}

impl EnginePolicy {
    pub fn managed(file: &ComposeFile) -> Option<Self> {
        file.engine.as_ref().map(|spec| Self::Managed {
            owner: file.path.clone(),
            spec: spec.clone(),
        })
    }

    pub fn external_from_file(file: &ComposeFile) -> Self {
        Self::ExternalFile {
            owner: file.path.clone(),
            expected: file.engine.clone(),
        }
    }

    pub fn external_overriding(file: &ComposeFile) -> Self {
        Self::ExternalFile {
            owner: file.path.clone(),
            expected: None,
        }
    }

    fn validate_project(&self, file: &ComposeFile) -> Result<()> {
        self.validate_engine_section(&file.path, file.engine.as_ref())
    }

    fn validate_engine_section(&self, path: &Path, engine: Option<&EngineSpec>) -> Result<()> {
        let path = canonical_compose_file(path);
        match self {
            Self::External if engine.is_some() => {
                Err(ComposeError::EngineSectionRequiresManagedStart { path })
            }
            Self::External => Ok(()),
            Self::ExternalFile { owner, expected } if &path == owner => {
                if expected.as_ref().is_some_and(|spec| engine != Some(spec)) {
                    Err(ComposeError::EngineRestartRequired { path })
                } else {
                    Ok(())
                }
            }
            Self::ExternalFile { owner, .. } if engine.is_some() => {
                Err(ComposeError::EngineAlreadyOwned {
                    owner: owner.clone(),
                    path,
                })
            }
            Self::ExternalFile { .. } => Ok(()),
            Self::Managed { owner, spec } if &path == owner => {
                if engine == Some(spec) {
                    Ok(())
                } else {
                    Err(ComposeError::EngineRestartRequired { path })
                }
            }
            Self::Managed { owner, .. } if engine.is_some() => {
                Err(ComposeError::EngineAlreadyOwned {
                    owner: owner.clone(),
                    path,
                })
            }
            Self::Managed { .. } => Ok(()),
        }
    }
}

/// Keeps one declaration for each container in a mutation batch.
///
/// Registry graphs and direct request lists can contain the same container
/// more than once. Identical declarations collapse into one edit. Conflicting
/// declarations reject the batch before the file is edited, so
/// argument order cannot select the winning declaration.
fn coalesce_containers(
    containers: Vec<crate::edit::NewContainer>,
) -> Result<Vec<crate::edit::NewContainer>> {
    let mut positions = BTreeMap::new();
    let mut unique: Vec<crate::edit::NewContainer> = Vec::with_capacity(containers.len());

    for container in containers {
        if let Some(&position) = positions.get(&container.key) {
            if unique[position] != container {
                return Err(ComposeError::InvalidWorkerSpec {
                    spec: container.key.clone(),
                    reason: format!(
                        "the requested workers resolve container '{}' to conflicting sources, \
                         versions, dependencies, or settings",
                        container.key
                    ),
                });
            }
            continue;
        }

        positions.insert(container.key.clone(), unique.len());
        unique.push(container);
    }

    Ok(unique)
}

/// Compares fields that change which workers run or how they depend on each other.
fn runtime_topology_changed(previous: &ComposeFile, next: &ComposeFile) -> bool {
    if previous.containers.len() != next.containers.len() {
        return true;
    }
    previous.containers.iter().any(|(key, container)| {
        next.containers.get(key).is_none_or(|next| {
            container.worker != next.worker || container.start_after != next.start_after
        })
    })
}

fn update_selector(explicit: Option<&str>, current: &str) -> String {
    explicit.unwrap_or(current).to_string()
}

/// Returns one root's reachable declarations after alias and instance reuse.
fn graph_members_for_root(
    containers: &[crate::edit::NewContainer],
    root: &str,
) -> BTreeSet<String> {
    let containers = containers
        .iter()
        .map(|container| (container.key.as_str(), container))
        .collect::<BTreeMap<_, _>>();
    let mut members = BTreeSet::new();
    let mut visit = vec![root.to_string()];
    while let Some(key) = visit.pop() {
        if !members.insert(key.clone()) {
            continue;
        }
        if let Some(container) = containers.get(key.as_str()) {
            visit.extend(container.start_after.iter().cloned());
        }
    }
    members
}

fn stale_graph_members(
    previous: &BTreeMap<String, BTreeSet<String>>,
    replacements: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeSet<String> {
    let mut next = previous.clone();
    for (root, nodes) in replacements {
        next.insert(root.clone(), nodes.clone());
    }
    let retained = next.values().flatten().collect::<BTreeSet<_>>();
    let roots = next.keys().collect::<BTreeSet<_>>();
    replacements
        .keys()
        .filter_map(|root| previous.get(root))
        .flatten()
        .filter(|node| !retained.contains(node) && !roots.contains(node))
        .cloned()
        .collect()
}

/// Containers `compose::add` wrote as dependencies of another request.
///
/// `compose::add` marks every container it writes, including the worker that
/// was asked for. That worker is a graph root in the lock and belongs to the
/// operator like a hand-written declaration, so only marked containers that
/// are not graph roots count as generated.
pub(crate) fn generated_dependencies(
    text: &str,
    compose: &crate::ComposeFile,
    graphs: &BTreeMap<String, BTreeSet<String>>,
) -> Result<BTreeSet<String>> {
    let mut generated = BTreeSet::new();
    for (key, container) in &compose.containers {
        if matches!(
            container.worker,
            crate::config::WorkerSource::Package { .. }
        ) && !graphs.contains_key(key)
            && crate::edit::is_generated_container(text, key)?
        {
            generated.insert(key.clone());
        }
    }
    Ok(generated)
}

/// Every container one package brings up: its locked graph plus the
/// dependencies the declarations name, transitively. The package is excluded.
fn reached_from(
    compose: &crate::ComposeFile,
    graphs: &BTreeMap<String, BTreeSet<String>>,
    root: &str,
) -> BTreeSet<String> {
    let mut visit: Vec<String> = compose
        .containers
        .get(root)
        .map(|container| container.start_after.clone())
        .unwrap_or_default();
    visit.extend(graphs.get(root).into_iter().flatten().cloned());
    let mut reached = BTreeSet::new();
    while let Some(key) = visit.pop() {
        if key == root || !reached.insert(key.clone()) {
            continue;
        }
        if let Some(container) = compose.containers.get(&key) {
            visit.extend(container.start_after.iter().cloned());
        }
    }
    reached
}

/// Select declared packages when no worker specs were supplied.
///
/// Every package moves to its latest release, except a generated dependency
/// another declared package reaches: it follows that package's graph, so the
/// update cannot pull it past a release its dependents accept. A generated
/// container nothing reaches is selected like any other package. An operator's
/// sandbox adapter moves only within this engine's contract major.
fn workers_to_update(
    compose: &crate::ComposeFile,
    workers: &[String],
    generated: &BTreeSet<String>,
    graphs: &BTreeMap<String, BTreeSet<String>>,
) -> Result<Vec<crate::edit::NewContainer>> {
    if !workers.is_empty() {
        return workers
            .iter()
            .map(|worker| crate::edit::parse_worker(worker))
            .collect();
    }

    let mut followers = compose
        .containers
        .iter()
        .filter(|(_, container)| {
            matches!(
                container.worker,
                crate::config::WorkerSource::Package { .. }
            )
        })
        .flat_map(|(key, _)| reached_from(compose, graphs, key))
        .filter(|key| generated.contains(key))
        .collect::<BTreeSet<_>>();
    // The sandbox step re-resolves a generated adapter within its contract major.
    let adapter = crate::sandbox::adapter_key(compose, crate::sandbox::adapter_name(compose))?;
    if let Some(adapter) = &adapter
        && generated.contains(adapter)
    {
        followers.insert(adapter.clone());
    }

    Ok(compose
        .containers
        .iter()
        .filter(|(key, _)| !followers.contains(*key))
        .filter_map(|(key, container)| match &container.worker {
            crate::config::WorkerSource::Package { reference } => Some(crate::edit::NewContainer {
                key: key.clone(),
                source: crate::edit::Source::Package {
                    reference: reference.clone(),
                    version: Some(if adapter.as_ref() == Some(key) {
                        crate::sandbox::ADAPTER_RANGE.to_string()
                    } else {
                        "latest".to_string()
                    }),
                },
                start_after: container.start_after.clone(),
                fields: serde_yaml::Mapping::new(),
            }),
            crate::config::WorkerSource::Path { .. } => None,
        })
        .collect())
}

/// Builds the registry roots of an update. The flag is true when every root is
/// an explicit exact version the file already declares, so nothing resolves.
fn update_roots(
    compose: &crate::ComposeFile,
    asked: &[crate::edit::NewContainer],
) -> Result<(Vec<crate::edit::NewContainer>, bool)> {
    let mut roots = Vec::with_capacity(asked.len());
    let mut all_explicit_exact_unchanged = true;
    for worker in asked {
        let crate::edit::Source::Package { version, .. } = &worker.source else {
            return Err(ComposeError::NotAPackageContainer {
                container: worker.key.clone(),
                kind: "path".to_string(),
            });
        };
        let Some(container) = compose.containers.get(&worker.key) else {
            return Err(ComposeError::UnknownContainer {
                container: worker.key.clone(),
            });
        };
        let crate::config::WorkerSource::Package { reference } = &container.worker else {
            return Err(ComposeError::NotAPackageContainer {
                container: worker.key.clone(),
                kind: "path".to_string(),
            });
        };

        let current_selector = container.version.as_deref().unwrap_or("*");
        all_explicit_exact_unchanged &= version.as_deref().is_some_and(|version| {
            version == current_selector && semver::Version::parse(version).is_ok()
        });
        roots.push(crate::edit::NewContainer {
            key: worker.key.clone(),
            source: crate::edit::Source::Package {
                reference: reference.clone(),
                version: Some(update_selector(version.as_deref(), current_selector)),
            },
            start_after: Vec::new(),
            fields: serde_yaml::Mapping::new(),
        });
    }
    Ok((roots, all_explicit_exact_unchanged))
}

/// Which containers an update asks the registry about, read from the file and its lock.
struct UpdateSelection {
    /// The containers named by the request (or selected by an update-all), before coalescing.
    requested: Vec<String>,
    /// One request per container.
    asked: Vec<crate::edit::NewContainer>,
    /// The keys of `asked`.
    requested_names: Vec<String>,
    /// The lock's graphs when no worker was named; empty otherwise, so an explicit exact
    /// no-op needs no readable lock.
    previous_graphs: BTreeMap<String, BTreeSet<String>>,
    /// The generated sandbox adapter, which the sandbox step moves rather than a root.
    generated_adapter: Option<String>,
}

/// Selects what `workers` asks an update to move: the named specs, or every declared package.
fn select_update(
    text: &str,
    compose: &crate::ComposeFile,
    workers: &[String],
) -> Result<UpdateSelection> {
    // Explicit exact no-ops must not need a readable lock. Only an
    // update-all needs graph ownership to select its roots up front.
    let previous_graphs = if workers.is_empty() {
        crate::lockfile::graphs(compose)?
    } else {
        BTreeMap::new()
    };
    let generated = generated_dependencies(text, compose, &previous_graphs)?;
    let asked = workers_to_update(compose, workers, &generated, &previous_graphs)?;
    let requested = asked
        .iter()
        .map(|worker| worker.key.clone())
        .collect::<Vec<_>>();
    let asked = coalesce_containers(asked)?;
    let requested_names = asked
        .iter()
        .map(|worker| worker.key.clone())
        .collect::<Vec<_>>();
    // `workers_to_update` leaves this to the sandbox step, which must still run.
    let generated_adapter =
        crate::sandbox::adapter_key(compose, crate::sandbox::adapter_name(compose))?
            .filter(|key| generated.contains(key));
    Ok(UpdateSelection {
        requested,
        asked,
        requested_names,
        previous_graphs,
        generated_adapter,
    })
}

/// Everything an update decided before it downloads, writes or restarts anything. The real
/// update acquires and persists it; `compose::update-check` reports it.
struct ResolvedUpdate {
    /// The compose text the update would write.
    edited: String,
    /// The compose file as `edited` declares it, with its resolved packages attached.
    current: crate::ComposeFile,
    prepared: crate::lockfile::PreparedLock,
    /// The containers the dependency plan declares.
    planned: BTreeSet<String>,
    /// Dependencies `compose::add` generated, which follow their graph.
    generated: BTreeSet<String>,
    /// Generated dependencies no updated graph includes any more; they stay as they are.
    unreached: Vec<String>,
    yaml_changed: bool,
    package_changed: bool,
    topology_changed: bool,
    /// The containers whose package changes, with the version they move from and to.
    changed_versions: BTreeMap<String, (Option<String>, String)>,
}

/// What an update writes: the edited compose text and the lock inputs.
struct UpdateEdit {
    edited: String,
    selected_versions: BTreeMap<String, String>,
    selections: BTreeMap<String, crate::registry::Selection>,
    resolved_graphs: BTreeMap<String, BTreeSet<String>>,
}

/// What the registry resolved for each planned container: its release and the
/// dependencies that release brings. Read before the plan is merged into the
/// compose file, where the origin of each edge is lost.
fn resolved_edges(plan: &crate::dependencies::Plan) -> BTreeMap<String, crate::dag::ResolvedEdges> {
    plan.containers
        .iter()
        .map(|container| {
            // Every planned package container has a release; the key is only a
            // fallback that names something rather than nothing.
            let package = plan
                .resolved_releases
                .get(&container.key)
                .cloned()
                .unwrap_or_else(|| container.key.clone());
            (
                container.key.clone(),
                crate::dag::ResolvedEdges {
                    package,
                    start_after: container.start_after.clone(),
                },
            )
        })
        .collect()
}

/// A cycle an update creates names the compose file or the package each of
/// its edges came from.
fn explain_update_cycle(
    error: ComposeError,
    declared: &crate::ComposeFile,
    path: &Path,
    resolved: &BTreeMap<String, crate::dag::ResolvedEdges>,
) -> ComposeError {
    let file = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    // The name lands in terminal output: a control character in it must not
    // move the cursor or recolour what follows.
    let file: String = file
        .chars()
        .map(|c| {
            if c.is_control() {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect();
    crate::dag::explain_cycle(error, declared, &file, resolved)
}

/// Applies an update plan to the compose text without touching the disk.
///
/// Each root's graph is read from the plan, which declares every dependency
/// an update reaches (declared ones included), so a generated container is
/// only removed once no root's new graph contains it.
fn apply_update_plan(
    text: &str,
    compose: &crate::ComposeFile,
    previous_graphs: &BTreeMap<String, BTreeSet<String>>,
    roots: &[crate::edit::NewContainer],
    plan: crate::dependencies::Plan,
) -> Result<UpdateEdit> {
    let resolved_graphs = roots
        .iter()
        .map(|root| {
            (
                root.key.clone(),
                graph_members_for_root(&plan.containers, &root.key),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let stale = stale_graph_members(previous_graphs, &resolved_graphs);
    let mut edited = text.to_string();
    for worker in &plan.containers {
        match crate::edit::upsert_container(&edited, worker)? {
            crate::edit::Outcome::Unchanged => {}
            crate::edit::Outcome::Replaced { text, .. } | crate::edit::Outcome::Added(text) => {
                edited = text;
            }
        }
    }
    let mut removable = BTreeSet::new();
    for container in stale {
        let generated_package = compose.containers.get(&container).is_some_and(|container| {
            matches!(
                container.worker,
                crate::config::WorkerSource::Package { .. }
            )
        }) && crate::edit::is_generated_container(&edited, &container)?;
        if generated_package {
            removable.insert(container);
        }
    }
    // A container that something staying in the file starts after is still
    // needed, even when no graph names it any more. A container the plan
    // declares counts only with the edges of its new graph: its old edges to
    // dropped dependencies go away with them (remove_container drops edges).
    let planned = plan
        .containers
        .iter()
        .map(|container| container.key.as_str())
        .collect::<BTreeSet<_>>();
    loop {
        let needed = compose
            .containers
            .iter()
            .filter(|(key, _)| !removable.contains(*key) && !planned.contains(key.as_str()))
            .flat_map(|(_, container)| container.start_after.iter())
            .chain(
                plan.containers
                    .iter()
                    .flat_map(|container| container.start_after.iter()),
            )
            .cloned()
            .collect::<BTreeSet<_>>();
        let before = removable.len();
        removable.retain(|key| !needed.contains(key));
        if removable.len() == before {
            break;
        }
    }
    if !removable.is_empty() {
        let keys: Vec<&str> = removable.iter().map(String::as_str).collect();
        edited = crate::edit::remove_containers(&edited, &keys)?;
    }
    Ok(UpdateEdit {
        edited,
        selected_versions: plan.selected_versions,
        selections: plan.selections,
        resolved_graphs,
    })
}

pub struct Daemon {
    /// What this daemon registered as. Fixed, and the same on every machine:
    /// what tells two daemons apart is the namespace, not the name.
    pub worker_name: String,
    /// This machine's identity — the `--id`, and the namespace it answers
    /// `compose::*` in. `id=` on a call is checked against it.
    pub daemon_namespace: String,
    /// An explicit CLI namespace for every project loaded by this daemon.
    /// When absent, each project keeps the namespace from its own file.
    project_namespace_override: Option<String>,
    pub engine_url: String,
    engine: Arc<EngineClient>,
    engine_policy: EnginePolicy,
    /// Every project this daemon has been asked about, keyed by the canonical
    /// path of its compose file. Nothing else identifies a project: a name
    /// someone chose would be a second identity, and a second identity can be
    /// pointed at the wrong file.
    /// The value is a per-key cell rather than the project itself, so two
    /// callers naming the same file wait on one load instead of each running
    /// their own. Two `Project::open` calls on one file both adopt the same
    /// surviving children, and the loser of the insert is still handed out.
    projects: Mutex<BTreeMap<PathBuf, Arc<OnceCell<Arc<Project>>>>>,
    /// Serialises read-edit-write-restart operations for each compose file.
    /// Different projects can still change in parallel, while two edits to one
    /// file cannot overwrite each other after reading the same source text.
    mutations: Mutex<BTreeMap<PathBuf, Arc<MutationLock>>>,
    /// Long-running mutations publish progress independently of their caller.
    pub operations: crate::operation::OperationManager,
    /// Set by `compose::stop`. The serve loop reads it and leaves through the
    /// same path a SIGTERM takes, so a remote stop and a local one cannot
    /// diverge in what they tear down.
    stop_requested: std::sync::atomic::AtomicBool,
    /// The next whole-project `up` takes over another copy of it (`--take-over`).
    take_over: std::sync::Mutex<Option<BTreeSet<String>>>,
    /// The open handover of this daemon's own name, until the name is moved.
    own_handover: std::sync::Mutex<Option<(String, String)>>,
    shutdown: crate::shutdown::ShutdownController,
    /// Joined before project state is cleared; supervision must not write later.
    supervisor: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The `compose::build` operations of each project, which `down` cancels and waits for.
    builds: Mutex<BTreeMap<PathBuf, Arc<BuildGate>>>,
    /// Set while an engine update runs, here or resumed after its restart: add, update, remove
    /// and build are refused rather than queued, since the restart would cancel them.
    /// A preview also needs to detect an update that ended while it was resolving.
    engine_update_running: tokio::sync::watch::Sender<bool>,
    /// The running engine update's operation, once it has one, for the refusals to name.
    engine_update_operation: std::sync::Mutex<Option<String>>,
    /// The latest stable iii release `compose::engine-check` looked up, for its next callers.
    latest_releases: crate::engine_update::LatestReleases,
}

/// One compose file's mutation lock, and what holds it: the compose function and its operation
/// id, which a `MUTATION_IN_PROGRESS` refusal names.
#[derive(Default)]
struct MutationLock {
    lock: Arc<Mutex<()>>,
    holder: std::sync::Mutex<Option<(&'static str, String)>>,
    /// Held for writing by a whole-project restart, from its stop to the end of its start, and
    /// for reading by a `compose::status` snapshot ([`Daemon::status_snapshot`]).
    restart: tokio::sync::RwLock<()>,
}

/// How long `compose::status` waits for a current snapshot of a project before it answers
/// `PROJECT_BUSY` ([`Daemon::current_status`]). A snapshot normally waits only for a commit, which
/// takes milliseconds; an `up` or a change holds the project for as long as its builds, image
/// pulls and starts take. Well below the 10 s read timeout of `compose::status`, and below the
/// 5 s that polling clients (such as the release proof and the smoke tests) give one call, so
/// the busy answer reaches them before they give up on the call.
pub(crate) const STATUS_BUSY_AFTER: Duration = Duration::from_secs(2);

/// A held mutation lock. It forgets its holder before it lets go, so a holder named is one
/// that holds the lock.
pub(crate) struct MutationGuard {
    entry: Arc<MutationLock>,
    _held: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for MutationGuard {
    fn drop(&mut self) {
        *self
            .entry
            .holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// Admission and cancellation for builds, including callers queued for mutation.
#[derive(Default)]
struct BuildGate {
    state: std::sync::Mutex<BuildGateState>,
}

#[derive(Default)]
struct BuildGateState {
    operations: BTreeMap<String, BuildOperation>,
    stopping: BTreeMap<String, Option<BTreeSet<String>>>,
}

struct BuildOperation {
    scope: BTreeSet<String>,
    cancel: crate::shutdown::ShutdownController,
    ended: tokio::sync::watch::Receiver<bool>,
}

fn overlaps(scope: &BTreeSet<String>, stopped: Option<&BTreeSet<String>>) -> bool {
    stopped.is_none_or(|stopped| !scope.is_disjoint(stopped))
}

struct RegisteredBuild {
    gate: Arc<BuildGate>,
    id: String,
    ended: tokio::sync::watch::Sender<bool>,
}

impl RegisteredBuild {
    fn set_scope(&self, scope: BTreeSet<String>) {
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stopping = state
            .stopping
            .values()
            .any(|stopped| overlaps(&scope, stopped.as_ref()));
        if let Some(operation) = state.operations.get_mut(&self.id) {
            operation.scope = scope;
            if stopping {
                operation.cancel.cancel();
            }
        }
    }
}

impl Drop for RegisteredBuild {
    fn drop(&mut self) {
        self.gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .operations
            .remove(&self.id);
        self.ended.send_replace(true);
    }
}

/// Keeps admission closed through teardown, not just until the old builds drain.
struct StoppingBuilds {
    gate: Arc<BuildGate>,
    id: String,
}

impl Drop for StoppingBuilds {
    fn drop(&mut self) {
        self.gate
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stopping
            .remove(&self.id);
    }
}

impl BuildGate {
    fn register(
        self: &Arc<Self>,
        id: &str,
        scope: BTreeSet<String>,
    ) -> (RegisteredBuild, crate::shutdown::ShutdownSignal) {
        let cancel = crate::shutdown::ShutdownController::default();
        let signal = cancel.signal();
        let (ended, ends) = tokio::sync::watch::channel(false);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .stopping
            .values()
            .any(|stopped| overlaps(&scope, stopped.as_ref()))
        {
            cancel.cancel();
        }
        state.operations.insert(
            id.to_string(),
            BuildOperation {
                scope,
                cancel,
                ended: ends,
            },
        );
        (
            RegisteredBuild {
                gate: Arc::clone(self),
                id: id.to_string(),
                ended,
            },
            signal,
        )
    }

    async fn stop(self: &Arc<Self>, scope: Option<BTreeSet<String>>) -> StoppingBuilds {
        let id = uuid::Uuid::new_v4().to_string();
        let waiting: Vec<_> = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let waiting = state
                .operations
                .values()
                .filter(|op| overlaps(&op.scope, scope.as_ref()))
                .map(|op| {
                    op.cancel.cancel();
                    op.ended.clone()
                })
                .collect();
            state.stopping.insert(id.clone(), scope);
            waiting
        };
        let guard = StoppingBuilds {
            gate: Arc::clone(self),
            id,
        };
        // Never await a lifecycle while holding the gate's state or its mutation lock.
        for mut ended in waiting {
            let _ = ended.wait_for(|ended| *ended).await;
        }
        guard
    }
}

/// The build's actual targets and the dependencies it may start, including a migrated adapter.
fn build_scope(file: &ComposeFile, worker: Option<&str>) -> Result<BTreeSet<String>> {
    if let Some(key) = worker
        && !file.containers.contains_key(key)
    {
        return Err(ComposeError::UnknownContainer {
            container: key.to_string(),
        });
    }
    let targets = file.containers.iter().filter(|(key, container)| {
        worker.map_or_else(
            || container.scripts.build.is_some() || crate::sandbox::migration_due(file, container),
            |worker| key.as_str() == worker,
        )
    });
    let mut scope = BTreeSet::new();
    for (key, container) in targets {
        scope.extend(crate::dag::dependency_closure(file, key));
        if (crate::sandbox::migration_due(file, container)
            || container
                .scripts
                .build_command()
                .is_some_and(crate::sandbox::is_sandbox_build))
            && let Some(adapter) =
                crate::sandbox::adapter_key(file, crate::sandbox::adapter_name(file))?
        {
            scope.extend(crate::dag::dependency_closure(file, &adapter));
        }
    }
    // Preparation migrates the project, even when the caller selected a host-only target.
    if file
        .containers
        .values()
        .any(|container| crate::sandbox::migration_due(file, container))
        && let Some(adapter) =
            crate::sandbox::adapter_key(file, crate::sandbox::adapter_name(file))?
    {
        scope.extend(crate::dag::dependency_closure(file, &adapter));
    }
    Ok(scope)
}

fn down_scope(file: &ComposeFile, target: Option<&str>) -> Result<Option<BTreeSet<String>>> {
    let Some(target) = target else {
        return Ok(None);
    };
    if !file.containers.contains_key(target) {
        return Err(ComposeError::UnknownContainer {
            container: target.to_string(),
        });
    }
    let mut affected: BTreeSet<_> = crate::dag::transitive_dependents(file, target)
        .into_iter()
        .collect();
    affected.insert(target.to_string());
    Ok(Some(affected))
}

impl Daemon {
    /// Connects and returns a daemon ready to serve `compose::*`.
    ///
    /// No project is loaded here: a daemon starts knowing nothing and learns
    /// about a project the first time a call names one.
    pub fn start(
        requested_engine_url: String,
        daemon_namespace: String,
        project_namespace_override: Option<String>,
        engine_policy: EnginePolicy,
    ) -> Arc<Self> {
        Self::start_with_shutdown(
            requested_engine_url,
            daemon_namespace,
            project_namespace_override,
            engine_policy,
            crate::shutdown::ShutdownController::default(),
            None,
        )
    }

    pub(crate) fn start_with_shutdown(
        requested_engine_url: String,
        daemon_namespace: String,
        project_namespace_override: Option<String>,
        engine_policy: EnginePolicy,
        shutdown: crate::shutdown::ShutdownController,
        // Says which handover of its own name this daemon is the replacement of.
        token: Option<&str>,
    ) -> Arc<Self> {
        // A managed file is the sole engine source. Public callers receive the
        // same guarantee as the CLI: workers and policy checks cannot point at
        // different engines even if a stale URL was passed separately.
        let engine_url = match &engine_policy {
            EnginePolicy::Managed { spec, .. } => spec.url.clone(),
            EnginePolicy::External | EnginePolicy::ExternalFile { .. } => requested_engine_url,
        };
        // The name stays fixed and the *namespace* carries the identity, so
        // the lease is `(daemon_namespace, compose)`: two machines coexist, and two
        // daemons claiming to be the same machine cannot.
        let engine = Arc::new(EngineClient::connect_replacing(
            &engine_url,
            DAEMON_WORKER_NAME,
            &daemon_namespace,
            token,
        ));

        let daemon = Arc::new(Self {
            worker_name: DAEMON_WORKER_NAME.to_string(),
            daemon_namespace,
            project_namespace_override,
            engine_url,
            engine: Arc::clone(&engine),
            engine_policy,
            projects: Mutex::new(BTreeMap::new()),
            mutations: Mutex::new(BTreeMap::new()),
            operations: crate::operation::OperationManager::new(engine.client()),
            stop_requested: std::sync::atomic::AtomicBool::new(false),
            take_over: Default::default(),
            own_handover: Default::default(),
            shutdown,
            supervisor: Mutex::new(None),
            builds: Mutex::new(BTreeMap::new()),
            engine_update_running: tokio::sync::watch::channel(false).0,
            engine_update_operation: std::sync::Mutex::new(None),
            latest_releases: Default::default(),
        });

        *daemon.supervisor.try_lock().expect("new supervisor slot") =
            Some(Self::supervise(&daemon));
        daemon
    }

    fn cancellation(&self, operation_id: &str) -> crate::shutdown::ShutdownSignal {
        let signal = self.shutdown.signal();
        match crate::operation::active(operation_id) {
            Some(operation) => signal.or(crate::shutdown::ShutdownSignal::from_receiver(
                operation.cancellation(),
            )),
            None => signal,
        }
    }

    /// [`Self::prepare`] for the operation `operation_id` names, or for work no operation owns,
    /// which only the daemon stopping cancels.
    async fn prepare_for<T>(
        &self,
        operation_id: Option<&str>,
        work: impl std::future::Future<Output = T>,
    ) -> Result<T> {
        match operation_id {
            Some(operation_id) => self.prepare(operation_id, work).await,
            // A cancellation of work nobody follows names no operation.
            None => self.shutdown.signal().run(work).await.ok_or_else(|| {
                ComposeError::OperationCancelled {
                    operation_id: String::new(),
                }
            }),
        }
    }

    /// Preparation is safe to drop; lifecycle work instead drains and rolls back.
    async fn prepare<T>(
        &self,
        operation_id: &str,
        work: impl std::future::Future<Output = T>,
    ) -> Result<T> {
        self.cancellation(operation_id)
            .run(work)
            .await
            .ok_or_else(|| ComposeError::OperationCancelled {
                operation_id: operation_id.to_string(),
            })
    }

    /// Makes the next whole-project `up` take over another copy of the project. `own_handover`
    /// is that of the daemon's name and its token, when another daemon holds it.
    pub(crate) fn set_take_over(
        &self,
        own_handover: Option<(String, String)>,
        leave_running: BTreeSet<String>,
    ) {
        *self.take_over() = Some(leave_running);
        *self.own_handover() = own_handover;
    }

    fn take_over(&self) -> std::sync::MutexGuard<'_, Option<BTreeSet<String>>> {
        self.take_over
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn own_handover(&self) -> std::sync::MutexGuard<'_, Option<(String, String)>> {
        self.own_handover
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Moves this daemon's name from the copy it took over to this one. Keeps trying, and
    /// keeps the handover open meanwhile: one that runs out refuses this daemon the name.
    pub(crate) async fn take_own_name_over(self: &Arc<Self>) {
        if self.move_own_name().await {
            return;
        }
        let daemon = self.clone();
        iii_compose_base::task::spawn(async move {
            let shutdown = daemon.shutdown.signal();
            loop {
                if shutdown
                    .clone()
                    .run(tokio::time::sleep(OWN_HANDOVER_RETRY))
                    .await
                    .is_none()
                    || daemon.engine.fatal_error().is_some()
                    || daemon.move_own_name().await
                {
                    return;
                }
            }
        });
    }

    /// Whether there is nothing left to move.
    async fn move_own_name(&self) -> bool {
        let Some((mut handover, token)) = self.own_handover().clone() else {
            return true;
        };
        // An engine that restarted gave it to whoever asked first. Opening a handover then
        // would be against itself, and in the way of the next copy's.
        if self.engine.holds_name(&self.worker_name).await {
            self.own_handover().take();
            return true;
        }
        match self
            .engine
            .open_handover_as(&self.daemon_namespace, &self.worker_name, &token, false)
            .await
        {
            Ok(renewed) => {
                handover = renewed;
                *self.own_handover() = Some((handover.clone(), token));
            }
            // Gone with a restart of the engine: the name is whoever asked for it first.
            Err(error) if crate::engine::nobody_holds_it(&error) => {}
            Err(error) => crate::report::daemon_line(&format!("compose::*: {error}"), true),
        }
        let moved = self
            .engine
            .complete_handover(
                &handover,
                &self.worker_name,
                None,
                OWN_HANDOVER_WAIT,
                OWN_HANDOVER_WAIT,
                Path::new(""),
            )
            .await;
        match moved {
            Ok(moved) => {
                if moved.from_a_holder {
                    self.engine.mark_took_over();
                }
                self.own_handover().take();
                true
            }
            Err(error) => {
                crate::report::daemon_line(
                    &format!("compose::* still answers from the other copy, trying again: {error}"),
                    true,
                );
                false
            }
        }
    }

    pub fn engine(&self) -> &EngineClient {
        &self.engine
    }

    /// The registration rejection that stopped this daemon, if any.
    pub fn fatal_error(&self) -> Option<iii_sdk::Error> {
        self.engine.fatal_error()
    }

    fn project_namespace(&self, file: &ComposeFile) -> String {
        crate::namespace::project_namespace(
            self.project_namespace_override.as_deref(),
            file.namespace.as_deref(),
        )
    }

    /// Resolves and acquires packages, then commits their lock to a loaded project.
    ///
    /// The caller holds this compose file's mutation lock through this call.
    /// Keep the candidate in memory until loading and metadata-lock acquisition
    /// finish, so cancellation cannot persist a partially prepared startup.
    async fn prepare_start_project(
        &self,
        file: &Path,
        frozen: bool,
        shutdown: &crate::shutdown::ShutdownSignal,
    ) -> Result<Arc<Project>> {
        let prepared = self.prepare_declared_project(file, frozen, Takes::Nothing, shutdown);
        Ok(prepared.await?.0)
    }

    /// [`Self::prepare_start_project`] for `compose::up`, which applies the file: also the file
    /// as declared on disk, resolved. A change that `compose::up` cannot apply worker by worker
    /// is refused here, before anything stops.
    async fn prepare_up_project(
        &self,
        file: &Path,
        frozen: bool,
        target: Option<&str>,
        shutdown: &crate::shutdown::ShutdownSignal,
    ) -> Result<PreparedProject> {
        self.prepare_declared_project(file, frozen, Takes::Edit(target), shutdown)
            .await
    }

    /// The prepared project, and the file as declared on disk, resolved.
    async fn prepare_declared_project(
        &self,
        file: &Path,
        frozen: bool,
        takes: Takes<'_>,
        shutdown: &crate::shutdown::ShutdownSignal,
    ) -> Result<PreparedProject> {
        // Only metadata, acquisition and commit are safe to drop. A replacement owns children.
        let ((project, declared, lock), updated_adapter) = shutdown
            .run(crate::report::in_project_scope(
                file,
                Box::pin(self.prepare_start_project_scoped(file, frozen, takes)),
            ))
            .await
            .ok_or_else(|| ComposeError::OperationCancelled {
                operation_id: "prepare-start".to_string(),
            })??;
        // `compose::up` restarts it as any worker the edit changes, with its VMs, all once.
        if !matches!(takes, Takes::Edit(_)) {
            Self::restart_updated_adapter(&project, updated_adapter, shutdown).await?;
        }
        Ok((project, declared, lock))
    }

    /// Restarts the adapter that preparation wrote, when it runs from another declaration.
    async fn restart_updated_adapter(
        project: &Project,
        updated_adapter: Option<String>,
        shutdown: &crate::shutdown::ShutdownSignal,
    ) -> Result<()> {
        if let Some(adapter) = updated_adapter
            && project.runs_outdated(&adapter).await
        {
            let restarted = Box::pin(project.restart_one_until_shutdown(
                &adapter,
                format!("{adapter}-update"),
                shutdown.clone(),
            ))
            .await;
            if shutdown.requested() {
                return Err(ComposeError::OperationCancelled {
                    operation_id: "prepare-start".to_string(),
                });
            }
            if restarted.status == OpStatus::Failed {
                let detail = restarted
                    .primary_error
                    .as_ref()
                    .map_or_else(String::new, |error| format!(": {}", error.message));
                crate::report::daemon_line(
                    &format!("{adapter}: did not restart on its new release{detail}"),
                    true,
                );
            }
        }
        Ok(())
    }

    /// [`Self::loaded_project`], but `None` for one that still loads: it runs nothing.
    async fn opened_project(&self, file: &Path) -> Option<Arc<Project>> {
        let key = canonical_compose_file(file);
        let cell = self.projects.lock().await.get(&key).cloned()?;
        cell.get().cloned()
    }

    /// [`Project::left_alone`] of the project `path` names, for a call that brings
    /// `.iii/workers/` to `file`: the directories that it must not touch.
    async fn left_alone(
        &self,
        path: &Path,
        file: &ComposeFile,
        restart: &[String],
    ) -> BTreeSet<String> {
        match self.opened_project(path).await {
            Some(project) => project.left_alone(file, restart).await,
            None => BTreeSet::new(),
        }
    }

    /// Refuses a file that no start accepts, for a call that stops workers and starts them again.
    fn check_start(&self, file: &ComposeFile) -> Result<()> {
        crate::manifest::validate_offline(file, &self.project_namespace(file)).map(drop)
    }

    /// [`Self::check_start`] of the file at `path` with its lock, for the daemon that comes after
    /// this one. That daemon takes an edited `engine:` section, but without one it runs no engine.
    pub(crate) fn check_file(&self, path: &Path) -> Result<()> {
        let mut file = ComposeFile::load(path)?;
        if file.engine.is_none() {
            let path = path.to_path_buf();
            return Err(ComposeError::EngineRestartRequired { path });
        }
        crate::lockfile::attach(&mut file)?;
        self.check_start(&file)
    }

    async fn prepare_start_project_scoped(
        &self,
        file: &Path,
        frozen: bool,
        takes: Takes<'_>,
    ) -> Result<(PreparedProject, Option<String>)> {
        let plan = self.plan_start(file, frozen, takes).await?;
        self.place_start(file, plan, takes).await
    }

    /// All of a start that can be refused: the file is checked, its packages are resolved and in
    /// the cache. Nothing of the project changes yet.
    async fn plan_start(&self, file: &Path, frozen: bool, takes: Takes<'_>) -> Result<StartPlan> {
        let read = StartPlan::read(file)?;
        let text = &read.0;
        let mut compose = ComposeFile::load(file)?;
        self.engine_policy.validate_project(&compose)?;
        let namespace = self.project_namespace(&compose);
        crate::manifest::validate_offline(&compose, &namespace)?;
        // Every worker registers in the project's namespace: no edit of one worker moves it. A
        // project this call loads reads the namespace from this file.
        if matches!(takes, Takes::Edit(_))
            && let Some(loaded) = self.loaded_project(file).await
        {
            if loaded.project_namespace != namespace {
                return Err(ComposeError::ProjectRestartRequired {
                    path: loaded.file_path().to_path_buf(),
                    change: format!(
                        "the project namespace changed from '{}' to '{namespace}'",
                        loaded.project_namespace
                    ),
                });
            }
            // Also when the engine policy takes no section, as with an engine URL given on the
            // command line: the section still names the sandbox adapter.
            if loaded.held_engine().await != compose.engine {
                return Err(ComposeError::EngineRestartRequired {
                    path: loaded.file_path().to_path_buf(),
                });
            }
        }
        let package_cache = crate::state::StateStore::package_cache()?;
        let mut edited = text.clone();
        // Declarations the held project takes whole: what the explicit VM mode rewrote.
        let mut rewritten = Vec::new();
        let mut updated_adapter = None;
        let prepared = if frozen {
            let prepared = crate::lockfile::prepare_frozen(&mut compose, &package_cache).await?;
            crate::sandbox::require_declared_adapter(&compose, &namespace)?;
            prepared
        } else {
            // A first lock-less start learns only from this pass that a VM
            // needs the adapter: resolving the adapter beside it saves the
            // round trip that would follow it.
            crate::registry::remembering(async {
                let mut prepared =
                    crate::sandbox::prepare_metadata_with_adapter_ahead(&mut compose, &namespace)
                        .await?;
                let path = compose.path.clone();
                if let Some(migration) =
                    crate::sandbox::migrate(&path, &mut edited, &mut compose, &mut prepared).await?
                {
                    rewritten.extend(migration.containers);
                    if let Some(crate::sandbox::AdapterChange::Upsert(adapter)) = migration.adapter
                    {
                        rewritten.push(adapter.key.clone());
                        updated_adapter = Some(adapter.key);
                    }
                }
                if let Some(crate::sandbox::AdapterChange::Upsert(adapter)) =
                    crate::sandbox::apply_adapter_change(
                        &path,
                        &mut edited,
                        &mut compose,
                        &namespace,
                        &mut prepared,
                        &mut BTreeSet::new(),
                        &mut BTreeMap::new(),
                        false,
                        false,
                    )
                    .await?
                {
                    let needs = crate::sandbox::needs(&compose, &namespace);
                    crate::report::daemon_line(
                        &format!(
                            "{}: sandbox adapter for: {}",
                            adapter.key,
                            crate::sandbox::needed_by(&needs).join(", ")
                        ),
                        false,
                    );
                }
                // Resolved first, the adapter `migrate` or the change added included: everything
                // downloads in one batch.
                prepared.install(&package_cache).await?;
                Ok::<_, ComposeError>(prepared)
            })
            .await?
        };
        // Again: the packages are in the cache now, with their manifests.
        self.check_start(&compose)?;
        Ok(StartPlan {
            read,
            edited,
            compose,
            prepared,
            rewritten,
            updated_adapter,
        })
    }

    /// Puts the packages of `plan` in place, and writes the file and the lock that it changed.
    async fn place_start(
        &self,
        file: &Path,
        plan: StartPlan,
        takes: Takes<'_>,
    ) -> Result<(PreparedProject, Option<String>)> {
        let StartPlan {
            read: (text, _),
            edited,
            compose,
            prepared,
            rewritten,
            updated_adapter,
        } = plan;
        let package_cache = crate::state::StateStore::package_cache()?;
        let mut keep = match (takes, self.opened_project(file).await) {
            (_, None) => BTreeSet::new(),
            (Takes::Nothing, Some(project)) => project.held_keys().await,
            (Takes::Stopped, Some(project)) => project.left_alone(&compose, &[]).await,
            (Takes::Edit(target), Some(project)) => {
                let edit = project
                    .pending_edit(&compose, target, &self.shutdown.signal())
                    .await
                    .unwrap_or_default();
                let mut keep = project.left_alone(&compose, &edit.touched()).await;
                // Their directories go once they are stopped.
                keep.extend(edit.removed);
                keep
            }
        };
        keep.retain(|key| !rewritten.contains(key));
        crate::lifecycle::materialize_packages(file, &package_cache, &prepared, &keep).await?;
        let project = self.project(file).await?;
        if edited != text {
            persist_mutation(file, &text, &edited, &prepared)?;
        }
        project
            .commit_prepared_packages(&compose, &prepared, &rewritten)
            .await?;
        Ok(((project, compose, prepared), updated_adapter))
    }

    /// The project `file` declares, loading it if this is the first time.
    ///
    /// Loading is idempotent: the same file reached twice is the same project,
    /// whether it was spelled relatively or absolutely, so there is no way to
    /// rebind one and no rebind to refuse.
    pub async fn project(&self, file: &Path) -> Result<Arc<Project>> {
        if file.is_relative() && !file.exists() {
            return Err(ComposeError::RelativeFileMissing {
                path: file.to_path_buf(),
                cwd: std::env::current_dir().unwrap_or_default(),
            });
        }
        let key = canonical_compose_file(file);

        // The map lock is held only long enough to claim the cell. Loading under
        // it would make one slow project block `compose::list` and every other
        // project on the daemon.
        let cell = {
            let mut projects = self.projects.lock().await;
            Arc::clone(projects.entry(key.clone()).or_default())
        };

        cell.get_or_try_init(|| async {
            let mut compose = ComposeFile::load(file)?;
            self.engine_policy.validate_project(&compose)?;
            // Validate before announcing: a project that cannot start is better
            // refused here than half-started later.
            let namespace = self.project_namespace(&compose);
            crate::manifest::validate_offline(&compose, &namespace)?;

            crate::lockfile::attach(&mut compose)?;

            let project = Project::open_with_shutdown(
                &self.daemon_namespace,
                namespace.clone(),
                compose,
                Arc::clone(&self.engine),
                self.engine_url.clone(),
                self.shutdown.clone(),
            )
            .await?;

            crate::report::daemon_line(
                &format!("project {} loaded into {namespace}", key.display()),
                false,
            );
            Ok(project)
        })
        .await
        .cloned()
    }

    /// The project `file` declares once a load of it finishes. Never starts
    /// one: a project read after a mutation reads the file it wrote.
    ///
    /// A load already under way is waited for, not skipped: it may have read
    /// the file before the caller's mutation wrote it, and would otherwise
    /// finish afterwards holding what the mutation replaced. Loading takes no
    /// daemon lock, so a caller holding the mutation lock cannot deadlock here.
    async fn loaded_project(&self, file: &Path) -> Option<Arc<Project>> {
        let key = canonical_compose_file(file);
        // The map lock is released before waiting, as in `project`.
        let cell = self.projects.lock().await.get(&key).cloned()?;
        // Holding no load, the cell runs this initializer, which fails and
        // leaves it empty for the next caller to load from the new file.
        cell.get_or_try_init(|| std::future::ready(Err(())))
            .await
            .ok()
            .cloned()
    }

    /// Every project that finished loading. A cell still being filled has no
    /// project to act on yet, so it is skipped rather than waited for: the
    /// listing membership does not wait for another project's initial load.
    /// Reading a loaded project's current status can still wait for its `up`.
    async fn loaded(&self) -> Vec<Arc<Project>> {
        self.projects
            .lock()
            .await
            .values()
            .filter_map(|cell| cell.get().cloned())
            .collect()
    }

    /// The compose file of every loaded project, for `compose::ps`.
    pub(crate) async fn project_files(&self) -> Vec<std::path::PathBuf> {
        self.loaded()
            .await
            .iter()
            .map(|project| project.file_path().to_path_buf())
            .collect()
    }

    /// Every loaded project, with a current snapshot for `compose::list`.
    ///
    /// Snapshots are acquired sequentially, not atomically across projects.
    /// A busy project can delay the list; cancellation fails the whole request
    /// rather than returning a partial list or stale containers.
    pub async fn list(&self) -> Result<Vec<serde_json::Value>> {
        let projects: Vec<Arc<Project>> = self.loaded().await;
        let mut listed = Vec::new();
        for project in projects {
            let containers = project.status().await?;
            listed.push(serde_json::json!({
                "namespace": project.project_namespace,
                "file": project.file_path(),
                "containers": containers,
            }));
        }
        Ok(listed)
    }

    /// Brings a project up, loading its file if this is the first time.
    ///
    /// A project already loaded reads its file again: the edit since the file it holds applies
    /// first ([`Project::up_declared_until_shutdown`]), and a file that does not load, or a change
    /// of the whole project, is refused before anything stops.
    ///
    /// Only `up` falls back to the compose file in the daemon's own directory:
    /// starting compose inside a project and saying `up` should be enough.
    pub async fn up(
        &self,
        file: Option<&Path>,
        container: Option<&str>,
        operation_id: String,
    ) -> Result<OpResult> {
        self.up_until_shutdown(
            file,
            container,
            operation_id.clone(),
            self.cancellation(&operation_id),
            false,
        )
        .await?
        .ok_or(ComposeError::OperationCancelled { operation_id })
    }

    /// Brings a project up using only a matching existing lock.
    pub async fn up_frozen(
        &self,
        file: Option<&Path>,
        container: Option<&str>,
        operation_id: String,
    ) -> Result<OpResult> {
        self.up_until_shutdown(
            file,
            container,
            operation_id.clone(),
            self.cancellation(&operation_id),
            true,
        )
        .await?
        .ok_or(ComposeError::OperationCancelled { operation_id })
    }

    /// Shared foreground and remote startup, cancelled by the same daemon source.
    pub(crate) async fn up_until_shutdown(
        &self,
        file: Option<&Path>,
        container: Option<&str>,
        operation_id: String,
        shutdown: crate::shutdown::ShutdownSignal,
        frozen: bool,
    ) -> Result<Option<OpResult>> {
        let shutdown = shutdown.or(self.cancellation(&operation_id));
        let file = self.resolve_file(file).await?;
        let file = file.as_path();
        let Some(_mutation) = shutdown
            .run(self.lock_mutation(file, "compose::up", &operation_id))
            .await
        else {
            return Ok(None);
        };
        // Drop only preparation; lifecycle startup must roll back owned children. Boxed as a
        // `dyn` future: the type of the whole preparation is too deep to check `Send` through.
        let prepare: PreparingUp<'_> =
            Box::pin(self.prepare_up_project(file, frozen, container, &shutdown));
        let prepared =
            crate::operation::reporting_downloads(crate::operation::active(&operation_id), prepare)
                .await;
        if shutdown.requested() {
            return Ok(None);
        }
        let (project, declared, lock) = prepared?;
        if shutdown.requested() {
            return Ok(None);
        }
        crate::report::in_project_scope(file, async {
            crate::report::containers_starting();
        })
        .await;
        let take_over = match container {
            None => self.take_over().take(),
            Some(_) => None,
        };
        if let Some(leave_running) = take_over {
            return Ok(project
                .take_over_until_shutdown(operation_id, shutdown, &leave_running)
                .await);
        }
        // Spec 5.3, as for `compose::add`: a worker whose package changed is rebuilt while it
        // still runs. One whose build fails keeps running on its old build and is not restarted.
        let Some(edit) = Box::pin(project.pending_edit(&declared, container, &shutdown)).await
        else {
            return Ok(None);
        };
        let cascaded = project.vms_restarting_with(&edit.restart).await;
        let rebuilt = Box::pin(self.rebuild_changed_packages(
            &project,
            &declared,
            &edit.restart,
            "up",
            &operation_id,
            &cascaded,
        ))
        .await;
        // A cancel during the rebuild answers what it already rebuilt.
        let rebuilt = rebuilt?;
        if shutdown.requested() {
            return Ok(None);
        }
        let held_back: BTreeSet<String> =
            rebuilt.failed.iter().map(|(key, _)| key.clone()).collect();
        let unbuilt = Self::rebuild_failures(&rebuilt.failed, &operation_id);
        // The file was read again and validated whole: its edit applies before the start.
        let after = (!edit.removed.is_empty()).then(|| declared.clone());
        let up = Box::pin(project.up_declared_until_shutdown(
            declared,
            container,
            &held_back,
            unbuilt,
            operation_id,
            shutdown,
        ))
        .await;
        if let Some(declared) = after {
            self.prune_removed(file, &declared, &lock).await;
        }
        Ok(up)
    }

    /// Deletes from `.iii/workers/` the directories of the workers that a call removed, once they
    /// are stopped.
    async fn prune_removed(
        &self,
        path: &Path,
        file: &ComposeFile,
        lock: &crate::lockfile::PreparedLock,
    ) {
        let materialized = async {
            let package_cache = crate::state::StateStore::package_cache()?;
            let keep = self.left_alone(path, file, &[]).await;
            crate::lifecycle::materialize_packages(path, &package_cache, lock, &keep).await
        };
        if let Err(error) = materialized.await {
            crate::report::daemon_line(
                &format!("could not bring .iii/workers/ in line with the lock: {error}"),
                true,
            );
        }
    }

    /// Adds containers to a project's file, then reconciles the project once.
    ///
    /// The file is the operator's, so it is edited rather than rewritten: see
    /// [`crate::edit`]. A request without a selector is pinned to the resolved
    /// version in the compose file. An explicit selector such as `next` stays
    /// in that file and its concrete result is recorded in the compose lock.
    ///
    /// Reconciliation leaves unchanged containers running, restarts existing
    /// declarations whose resolved version changed, and starts declarations
    /// that are new. A failed start leaves the file as edited and reports the
    /// failure: the edit is what was asked for, and undoing it would hide the
    /// reason the project will not start.
    pub async fn add(
        &self,
        file: Option<&Path>,
        workers: &[String],
        operation_id: String,
    ) -> Result<MutationOutcome> {
        let workers = workers
            .iter()
            .cloned()
            .map(crate::edit::WorkerInput::Spec)
            .collect::<Vec<_>>();
        self.add_configured(file, &workers, operation_id).await
    }

    /// Adds worker specs or full container declarations in one atomic file edit.
    pub async fn add_configured(
        &self,
        file: Option<&Path>,
        workers: &[crate::edit::WorkerInput],
        operation_id: String,
    ) -> Result<MutationOutcome> {
        let path = self.resolve_file(file).await?;
        let path = path.as_path();
        crate::report::in_project_scope(
            path,
            self.add_configured_scoped(Some(path), workers, operation_id),
        )
        .await
    }

    /// Refuses what the connection `by` may not have added, before anything changes.
    pub(crate) async fn ask_to_add(
        &self,
        file: Option<&Path>,
        workers: &[crate::edit::WorkerInput],
        by: Option<&str>,
    ) -> std::result::Result<(), iii_sdk::Error> {
        // What is not right in a request is said by the add itself.
        let parsed = workers.iter().map(crate::edit::WorkerInput::parse);
        let Ok(parsed) = parsed.collect::<Result<Vec<_>>>() else {
            return Ok(());
        };
        let path = self.resolve_file(file).await.ok();
        let loaded = path.and_then(|path| ComposeFile::load(&path).ok());
        let workers = crate::identity::as_it_would_run(&parsed, loaded.as_ref());
        crate::identity::may_add(self.engine(), by, workers).await
    }

    async fn add_configured_scoped(
        &self,
        file: Option<&Path>,
        workers: &[crate::edit::WorkerInput],
        operation_id: String,
    ) -> Result<MutationOutcome> {
        if workers.is_empty() {
            return Err(ComposeError::InvalidWorkerSpec {
                spec: String::new(),
                reason: "no worker was named. Pass one or more worker=<name|name@version|./path> arguments"
                    .to_string(),
            });
        }

        let path = self.resolve_file(file).await?;

        let path = path.as_path();
        self.validate_engine_policy_file(path)?;
        let mut asked = workers
            .iter()
            .map(crate::edit::WorkerInput::parse)
            .collect::<Result<Vec<_>>>()?;
        // The router is built into the engine: `iii-sandbox` asks for its adapter.
        let mut pin_adapter = None;
        if asked.iter().any(crate::sandbox::is_iii_sandbox) {
            let mut file = ComposeFile::load(path)?;
            crate::lockfile::attach(&mut file)?;
            let adapter = self
                .prepare(&operation_id, crate::sandbox::iii_sandbox_request(&file))
                .await??;
            if crate::sandbox::adapter_key(&file, crate::sandbox::adapter_name(&file))?.is_none() {
                pin_adapter = Some(adapter.key.clone());
            }
            for worker in asked
                .iter_mut()
                .filter(|worker| crate::sandbox::is_iii_sandbox(worker))
            {
                *worker = crate::edit::NewContainer {
                    start_after: std::mem::take(&mut worker.start_after),
                    fields: std::mem::take(&mut worker.fields),
                    ..adapter.clone()
                };
            }
        }
        let declarations = coalesce_containers(asked.clone())?;
        let asked_keys: BTreeSet<String> = asked.iter().map(|worker| worker.key.clone()).collect();
        let operation = crate::operation::active(&operation_id);
        // The plan is made against a snapshot, unlocked. Only the file it was
        // made against is ever edited: a file that moved underneath (another
        // add declaring one of this graph's dependencies as `path://`, say)
        // is planned again, and past the limit the add fails for a retry.
        let mut replans = 0;
        let (_mutation, text, wanted, aliases, selected_versions, selections, resolved_graphs) = loop {
            let AddPlan {
                snapshot,
                mut wanted,
                aliases,
                selected_versions,
                mut selections,
                resolved_graphs,
            } = self
                .prepare(
                    &operation_id,
                    self.plan_add(path, &declarations, &asked_keys, &operation_id),
                )
                .await??;
            if let Some(key) = &pin_adapter {
                let selection =
                    selections
                        .get_mut(key)
                        .ok_or_else(|| ComposeError::InvalidWorkerSpec {
                            spec: key.clone(),
                            reason: "the adapter graph has no selected package metadata".into(),
                        })?;
                selection.derived_pin = selection.root_binding.is_some();
                for declaration in wanted
                    .iter_mut()
                    .filter(|declaration| &declaration.key == key)
                {
                    if let crate::edit::Source::Package { version, .. } = &mut declaration.source {
                        *version = Some(selection.package.version.clone());
                    }
                }
            }
            let mutation = self
                .prepare(
                    &operation_id,
                    self.lock_mutation(path, "compose::add", &operation_id),
                )
                .await?;
            if operation
                .as_ref()
                .is_some_and(|operation| operation.is_cancelled())
            {
                return Err(ComposeError::OperationCancelled { operation_id });
            }
            let text = std::fs::read_to_string(path).map_err(|source| ComposeError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            if text == snapshot {
                break (
                    mutation,
                    text,
                    wanted,
                    aliases,
                    selected_versions,
                    selections,
                    resolved_graphs,
                );
            }
            if replans == ADD_REPLAN_LIMIT {
                return Err(ComposeError::AddPlanStale {
                    path: path.to_path_buf(),
                    replans,
                });
            }
            replans += 1;
            crate::report::daemon_line(
                &format!(
                    "{}: changed while this add resolved its graph; planning again",
                    path.display()
                ),
                true,
            );
        };
        self.validate_engine_policy_text(path, &text)?;
        let declared = crate::ComposeFile::parse_as_loaded(&text, path)?;
        for alias in aliases {
            crate::registry::warn_alias(
                &alias.container,
                &alias.reference,
                Some(&alias.canonical),
                operation.as_deref(),
            )
            .await;
        }
        let mut edited = text.clone();
        let mut added: Vec<String> = Vec::new();
        let mut replaced: Vec<String> = Vec::new();
        let mut restart: Vec<String> = Vec::new();
        for container in &wanted {
            match crate::edit::upsert_container(&edited, container)? {
                crate::edit::Outcome::Unchanged => {}
                crate::edit::Outcome::Added(text) => {
                    edited = text;
                    added.push(container.key.clone());
                }
                crate::edit::Outcome::Replaced { text, from, to } => {
                    edited = text;
                    replaced.push(format!("{} {from} to {to}", container.key));
                    restart.push(container.key.clone());
                }
            }
        }

        let requested = asked
            .iter()
            .map(|worker| worker.key.clone())
            .collect::<Vec<_>>();
        let container = requested[0].clone();

        let mut current = crate::ComposeFile::parse_as_loaded(&edited, path)?;
        let package_cache = crate::state::StateStore::package_cache()?;
        let mut selected_versions = selected_versions;
        let mut force = selected_versions.keys().cloned().collect();
        let mut prepared = self
            .prepare(
                &operation_id,
                crate::lockfile::prepare_metadata_with_plan(
                    &mut current,
                    &force,
                    &selected_versions,
                    &selections,
                ),
            )
            .await??;
        let namespace = self.project_namespace(&current);
        // What it adds runs in a VM the way a migrated container does (spec 7.1), and what is
        // still due is migrated with it.
        let added_keys: BTreeSet<String> = added.iter().cloned().collect();
        let migration = self
            .prepare(
                &operation_id,
                crate::sandbox::rewrite_due(
                    path,
                    &mut edited,
                    &mut current,
                    &mut prepared,
                    &added_keys,
                ),
            )
            .await??;
        let adapter = self
            .prepare(
                &operation_id,
                crate::sandbox::apply_adapter_change(
                    path,
                    &mut edited,
                    &mut current,
                    &namespace,
                    &mut prepared,
                    &mut force,
                    &mut selected_versions,
                    false,
                    false,
                ),
            )
            .await??;
        self.prepare(
            &operation_id,
            crate::operation::reporting_downloads(
                operation.clone(),
                prepared.install(&package_cache),
            ),
        )
        .await??;
        let yaml_changed =
            !added.is_empty() || !replaced.is_empty() || adapter.is_some() || migration.is_some();
        for (root, nodes) in resolved_graphs {
            prepared.replace_graph(&root, nodes);
        }

        if !yaml_changed && !prepared.changed() {
            let version = prepared.resolved_version(&container).map(str::to_string);
            // A retry finishes what a failed rebuild left (spec 5.3).
            if let Some(outcome) = Box::pin(self.finish_pending_rebuilds(
                path,
                "add",
                &operation_id,
                Some(&container),
                &requested,
                version.clone(),
                &wanted.iter().map(|worker| worker.key.clone()).collect(),
            ))
            .await?
            {
                return Ok(outcome);
            }
            if let Some(outcome) = Box::pin(self.start_requested_not_running(
                path,
                &operation_id,
                &container,
                &requested,
                version.clone(),
            ))
            .await?
            {
                return Ok(outcome);
            }
            return Ok(MutationOutcome::from_operations(
                OpStatus::Ok,
                false,
                Some(&container),
                Some(&requested),
                version,
                std::iter::empty::<&OpResult>(),
            ));
        }

        self.prepare(&operation_id, std::future::ready(())).await?;
        let opened = self.opened_project(path).await;
        // The path workers this add changes, and those it names, brings, or generates that run
        // something else. An edit by hand of another worker waits for the next `compose::up`.
        let outdated = match &opened {
            Some(project) => project.outdated(&current).await,
            None => Vec::new(),
        };
        restart.retain(|key| {
            current.containers.get(key).is_some_and(|container| {
                matches!(container.worker, crate::config::WorkerSource::Path { .. })
            })
        });
        let adapters = migration
            .iter()
            .filter_map(|migration| migration.adapter.as_ref());
        let adapters = adapters.chain(&adapter).filter_map(|change| match change {
            crate::sandbox::AdapterChange::Upsert(adapter) => Some(&adapter.key),
            crate::sandbox::AdapterChange::Remove(_) => None,
        });
        for key in wanted.iter().map(|worker| &worker.key).chain(adapters) {
            let changed = prepared.package_changed(key) && declared.containers.contains_key(key);
            if (changed || outdated.contains(key)) && !restart.contains(key) {
                restart.push(key.clone());
            }
        }
        if !restart.is_empty() {
            self.check_start(&current)?;
        }
        // A VM ends with its adapter: one whose adapter restarts here cannot stay on its old build.
        let cascaded = match &opened {
            Some(project) => project.vms_restarting_with(&restart).await,
            None => Vec::new(),
        };
        let keep = self.left_alone(path, &current, &restart).await;
        crate::lifecycle::materialize_packages(path, &package_cache, &prepared, &keep).await?;
        persist_mutation(path, &text, &edited, &prepared)?;

        let project = self.project(path).await?;
        // Spec 5.3: what changed package is rebuilt while it still runs; one whose build fails
        // keeps running on its old build, and is not restarted.
        let rebuilt = Box::pin(self.rebuild_changed_packages(
            &project,
            &current,
            &restart,
            "add",
            &operation_id,
            &cascaded,
        ))
        .await?;
        let unbuilt_keys: Vec<String> = rebuilt.failed.iter().map(|(key, _)| key.clone()).collect();
        restart.retain(|key| !unbuilt_keys.contains(key));
        let unbuilt = Self::rebuild_failures(&rebuilt.failed, &operation_id);
        let root_operation_id = operation_id.clone();
        let (restarted, up, interrupted) = project
            .reconcile_file(current, &restart, operation_id)
            .await;
        if interrupted {
            return Err(ComposeError::OperationCancelled {
                operation_id: root_operation_id,
            });
        }
        let status = if up.status == OpStatus::Failed
            || !unbuilt.is_empty()
            || restarted
                .iter()
                .any(|result| result.status == OpStatus::Failed)
        {
            OpStatus::Failed
        } else {
            OpStatus::Ok
        };
        let version = prepared.resolved_version(&container).map(str::to_string);
        let operations = unbuilt
            .iter()
            .chain(restarted.iter())
            .chain(std::iter::once(&up));
        Ok(MutationOutcome::from_operations(
            status,
            true,
            Some(&container),
            Some(&requested),
            version,
            operations,
        ))
    }

    /// Everything `add_configured` does before it takes the mutation lock:
    /// expand the asked workers into their registry graphs against the
    /// declaration as it stands, keep the pins the operator already wrote, and
    /// retain the exact registry selections needed to prepare the lock. Registry
    /// calls run unlocked; artifact acquisition happens only after the plan is
    /// confirmed against the same file snapshot.
    /// Returns the text the plan was made against with the plan, so the caller
    /// can tell whether that declaration is still the one it is editing.
    async fn plan_add(
        &self,
        path: &Path,
        declarations: &[crate::edit::NewContainer],
        asked_keys: &BTreeSet<String>,
        operation_id: &str,
    ) -> Result<AddPlan> {
        let snapshot = std::fs::read_to_string(path).map_err(|source| ComposeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut declared = ComposeFile::parse_as_loaded(&snapshot, path)?;
        crate::lockfile::attach(&mut declared)?;
        let mut plan =
            crate::dependencies::plan(&declared, declarations, &crate::dependencies::Policy::Add)
                .await?;
        let mut selected_versions = std::mem::take(&mut plan.selected_versions);
        plan.containers = keep_declared_dependencies(
            plan.containers,
            asked_keys,
            &declared,
            &mut selected_versions,
        );
        let resolved_graphs = declarations
            .iter()
            .filter(|worker| matches!(worker.source, crate::edit::Source::Package { .. }))
            .map(|worker| {
                (
                    worker.key.clone(),
                    graph_members_for_root(&plan.containers, &worker.key),
                )
            })
            .collect();
        let operation = crate::operation::active(operation_id);
        if operation
            .as_ref()
            .is_some_and(|operation| operation.is_cancelled())
        {
            return Err(ComposeError::OperationCancelled {
                operation_id: operation_id.to_string(),
            });
        }
        plan.selections
            .retain(|key, _| selected_versions.contains_key(key));
        Ok(AddPlan {
            selections: plan.selections,
            snapshot,
            wanted: plan.containers,
            aliases: plan.aliases,
            selected_versions,
            resolved_graphs,
        })
    }

    /// Moves declared containers to other versions of the same packages.
    ///
    /// `worker=state` refreshes the selector already declared in the file,
    /// including an exact version. `worker=state@latest` explicitly moves it
    /// to the registry's latest channel. The complete dependency graph is
    /// resolved again by the planner `compose::add` uses, so a worker that is
    /// both requested and needed by another request is declared once, and
    /// declared dependencies follow the graph (see [`crate::dependencies::Policy`]).
    /// An empty worker list selects every declared package at its latest
    /// version, using its existing registry reference, except generated
    /// dependencies another package reaches. Path workers are skipped.
    ///
    /// The complete batch is validated and edited in memory before one atomic
    /// write. A changed batch restarts the project once.
    pub async fn update(
        &self,
        file: Option<&Path>,
        workers: &[String],
        operation_id: String,
    ) -> Result<MutationOutcome> {
        let path = self.resolve_file(file).await?;
        let path = path.as_path();
        crate::report::in_project_scope(
            path,
            self.update_scoped(Some(path), workers, operation_id, None, Cause::Print),
        )
        .await
    }

    /// What `compose::update` of `workers` would write, with their packages already in the cache,
    /// without writing it or restarting anything: an engine update prepares the workers of the
    /// engine it installs while this one still runs them, and writes this just before it
    /// restarts. `None` when nothing would change. The caller holds `file`'s mutation lock.
    pub(crate) async fn stage_update(
        &self,
        file: &Path,
        workers: &[String],
        operation_id: String,
    ) -> Result<Option<StagedUpdate>> {
        let mut staged = None;
        // The engine update prints the cause on its own line.
        Box::pin(crate::report::in_project_scope(
            file,
            self.update_scoped(
                Some(file),
                workers,
                operation_id,
                Some(&mut staged),
                Cause::Elsewhere,
            ),
        ))
        .await?;
        Ok(staged)
    }

    /// What [`Self::update`] would do with the same file and workers, without doing it.
    ///
    /// It selects and resolves through the same steps ([`select_update`], [`update_roots`],
    /// [`Self::resolve_update`]), then stops before anything is downloaded, written or
    /// restarted, and answers what the update would move and why every other worker stays. It
    /// prints nothing on the daemon's console: the resolution's lines would describe steps it
    /// does not take. Like `compose::engine-check` it takes no mutation lock, so it never makes
    /// a change wait: it reads the file and its lock as they are, and a check that runs while
    /// another change writes them may answer from a mix of the two, or fail; asked again, it
    /// answers for what was written. During an engine update, which is about to replace the
    /// file and its lock, it is refused (`ENGINE_UPDATE_RUNNING`). A rebuild an earlier add or
    /// update left unfinished is not part of the plan.
    pub async fn update_check(
        &self,
        file: Option<&Path>,
        workers: &[String],
    ) -> Result<crate::update_plan::UpdatePlan> {
        let updates = self.engine_update_running.subscribe();
        self.refuse_during_engine_update()?;
        let result = crate::report::quietly(self.update_check_scoped(file, workers)).await;
        // The update may have both started and ended since the first check.
        if updates.has_changed().unwrap_or(true) {
            return Err(self.engine_update_running());
        }
        result
    }

    async fn update_check_scoped(
        &self,
        file: Option<&Path>,
        workers: &[String],
    ) -> Result<crate::update_plan::UpdatePlan> {
        use crate::update_plan::{Resolution, UpdatePlan};

        let path = self.resolve_file(file).await?;
        let path = path.as_path();
        let text = std::fs::read_to_string(path).map_err(|source| ComposeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let compose = crate::ComposeFile::parse_as_loaded(&text, path)?;
        self.engine_policy.validate_project(&compose)?;
        let selection = select_update(&text, &compose, workers)?;
        let unchanged = |considered: &[String]| {
            // The update resolves nothing here and needs no readable lock, so neither does this.
            let locked = crate::lockfile::locked_versions(&compose).unwrap_or_default();
            UpdatePlan::unchanged(&compose, &locked, considered.iter().cloned().collect())
        };
        if selection.requested_names.is_empty() && selection.generated_adapter.is_none() {
            return Ok(unchanged(&[]));
        }
        let (roots, all_explicit_exact_unchanged) = update_roots(&compose, &selection.asked)?;
        if all_explicit_exact_unchanged && !roots.is_empty() {
            return Ok(unchanged(&selection.requested_names));
        }
        // What each container moves from: the version its lock entry holds, even one that no
        // longer matches the declaration, so a selector edited by hand reads as what it is.
        let locked = crate::lockfile::locked_versions(&compose)?;
        let resolved = self
            .resolve_update(
                path,
                &text,
                &compose,
                workers,
                selection.previous_graphs,
                selection.generated_adapter.as_ref(),
                &roots,
                // No operation runs: only the daemon stopping cancels a check.
                None,
            )
            .await?;
        let locked_after = resolved
            .current
            .containers
            .keys()
            .filter_map(|key| {
                resolved
                    .prepared
                    .resolved_version(key)
                    .map(|version| (key.clone(), version.to_string()))
            })
            .collect();
        let mut considered = resolved.planned.clone();
        considered.extend(selection.generated_adapter);
        Ok(UpdatePlan::new(Resolution {
            before: &compose,
            after: &resolved.current,
            locked_before: &locked,
            locked_after,
            // Every package that changes, also one the lock refreshes at the same version.
            moved: resolved
                .current
                .containers
                .keys()
                .filter(|key| resolved.prepared.package_changed(key))
                .cloned()
                .collect(),
            considered,
            unreached: resolved.unreached.iter().cloned().collect(),
            generated: &resolved.generated,
            file_changed: resolved.yaml_changed,
            lock_changed: resolved.prepared.changed(),
            restart: resolved.package_changed || resolved.topology_changed,
        }))
    }

    /// Resolves an update as far as it goes without effects: the dependency plan, the edited
    /// compose text, the lock's new metadata and the sandbox adapter step. It downloads and
    /// writes nothing, so [`Self::update`] and [`Self::update_check`] share every decision. Its
    /// steps print their own lines (alias warnings, a lock note, the sandbox migration, a
    /// generated dependency left behind), which [`crate::report::quietly`] silences for the
    /// check.
    #[allow(clippy::too_many_arguments)]
    async fn resolve_update(
        &self,
        path: &Path,
        text: &str,
        compose: &crate::ComposeFile,
        workers: &[String],
        previous_graphs: BTreeMap<String, BTreeSet<String>>,
        generated_adapter: Option<&String>,
        roots: &[crate::edit::NewContainer],
        operation_id: Option<&str>,
    ) -> Result<ResolvedUpdate> {
        let locked_before = crate::lockfile::concrete_versions(compose)?;
        let previous_graphs = if workers.is_empty() {
            previous_graphs
        } else {
            crate::lockfile::graphs(compose)?
        };
        let generated = generated_dependencies(text, compose, &previous_graphs)?;
        let mut declared = compose.clone();
        crate::lockfile::attach(&mut declared)?;
        let namespace = self.project_namespace(&declared);
        // The generated adapter goes once this edit leaves no VM needing it, which `--no-vm`
        // can't tell: `needs` has only the VMs of this host.
        let allow_remove =
            !crate::sandbox::no_vm() && !crate::sandbox::needs(&declared, &namespace).is_empty();
        let plan = self
            .prepare_for(
                operation_id,
                crate::dependencies::plan(
                    &declared,
                    roots,
                    &crate::dependencies::Policy::Update {
                        generated: generated.clone(),
                    },
                ),
            )
            .await??;
        let operation = operation_id.and_then(crate::operation::active);
        for alias in &plan.aliases {
            crate::registry::warn_alias(
                &alias.container,
                &alias.reference,
                Some(&alias.canonical),
                operation.as_deref(),
            )
            .await;
        }
        let planned = plan
            .containers
            .iter()
            .map(|container| container.key.clone())
            .collect::<BTreeSet<_>>();
        let resolved_edges = resolved_edges(&plan);
        let UpdateEdit {
            mut edited,
            mut selected_versions,
            selections,
            resolved_graphs,
        } = apply_update_plan(text, compose, &previous_graphs, roots, plan)?;
        // A generated dependency no updated graph includes any more, but that
        // something else still starts after, is left as it is. Say so rather
        // than let it silently stop moving.
        let mut unreached = Vec::new();
        if workers.is_empty() {
            for key in generated
                .iter()
                .filter(|key| !planned.contains(*key) && generated_adapter != Some(*key))
            {
                if crate::edit::is_generated_container(&edited, key)? {
                    crate::report::daemon_line(
                        &format!(
                            "{key}: not updated, because no updated dependency graph includes it any more; \
                             update it with compose::update worker={key}@latest or remove it"
                        ),
                        true,
                    );
                    unreached.push(key.clone());
                }
            }
        }

        let mut current = crate::ComposeFile::parse_as_loaded(&edited, path)
            .map_err(|error| explain_update_cycle(error, compose, path, &resolved_edges))?;
        let mut force = selected_versions.keys().cloned().collect();
        let mut prepared = self
            .prepare_for(
                operation_id,
                crate::lockfile::prepare_metadata_with_plan(
                    &mut current,
                    &force,
                    &selected_versions,
                    &selections,
                ),
            )
            .await??;
        let _ = self
            .prepare_for(
                operation_id,
                crate::sandbox::migrate(path, &mut edited, &mut current, &mut prepared),
            )
            .await??;
        let _ = self
            .prepare_for(
                operation_id,
                crate::sandbox::apply_adapter_change(
                    path,
                    &mut edited,
                    &mut current,
                    &namespace,
                    &mut prepared,
                    &mut force,
                    &mut selected_versions,
                    true,
                    allow_remove,
                ),
            )
            .await??;
        // Match persist_mutation. The adapter can undo an earlier selector edit.
        let yaml_changed = edited != text;
        let topology_changed = runtime_topology_changed(compose, &current);
        for (root, nodes) in resolved_graphs {
            // Updating a generated adapter asks for a version, not for the adapter: a graph root
            // would keep it after the last VM.
            if !(generated.contains(&root) && generated_adapter == Some(&root)) {
                prepared.replace_graph(&root, nodes);
            }
        }
        let package_changed = selected_versions
            .keys()
            .any(|container| prepared.package_changed(container));
        let changed_versions = selected_versions
            .keys()
            .filter(|worker| prepared.package_changed(worker))
            .filter_map(|worker| {
                prepared.resolved_version(worker).map(|to| {
                    (
                        worker.clone(),
                        (locked_before.get(worker).cloned(), to.to_string()),
                    )
                })
            })
            .collect();
        Ok(ResolvedUpdate {
            edited,
            current,
            prepared,
            planned,
            generated,
            unreached,
            yaml_changed,
            package_changed,
            topology_changed,
            changed_versions,
        })
    }

    /// Runs one update under the project's mutation lock (a staging, under the
    /// lock its caller holds) and settles its terminal rows before that lock is
    /// released: another update of the project can then neither replace them
    /// before they are settled nor have its own rows settled by this one.
    async fn update_scoped(
        &self,
        file: Option<&Path>,
        workers: &[String],
        operation_id: String,
        stage: Option<&mut Option<StagedUpdate>>,
        cause: Cause,
    ) -> Result<MutationOutcome> {
        let path = self.resolve_file(file).await?;
        let path = path.as_path();
        let _mutation = if stage.is_some() {
            None
        } else {
            Some(
                self.prepare(
                    &operation_id,
                    self.lock_mutation(path, "compose::update", &operation_id),
                )
                .await?,
            )
        };
        // Declared after the lock, so even a dropped update cancels its rows
        // before the lock is released.
        let mut overlay = UpdateOverlayGuard::new(path, &operation_id);
        // Type-erased: proving Send through the whole update's future from
        // the engine update's spawn otherwise exceeds the recursion limit.
        let locked: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<MutationOutcome>> + Send + '_>,
        > = Box::pin(self.update_locked(path, workers, operation_id.clone(), stage, &mut overlay));
        let result = locked.await;
        overlay.settle(&result, cause);
        result
    }

    /// The update itself, under the lock `update_scoped` holds; `overlay`
    /// opens its rows.
    async fn update_locked(
        &self,
        path: &Path,
        workers: &[String],
        operation_id: String,
        stage: Option<&mut Option<StagedUpdate>>,
        overlay: &mut UpdateOverlayGuard,
    ) -> Result<MutationOutcome> {
        let staging = stage.is_some();
        let text = std::fs::read_to_string(path).map_err(|source| ComposeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let compose = crate::ComposeFile::parse_as_loaded(&text, path)?;
        self.engine_policy.validate_project(&compose)?;
        let UpdateSelection {
            requested,
            asked,
            requested_names,
            previous_graphs,
            generated_adapter,
        } = select_update(&text, &compose, workers)?;
        let primary = requested.first().map(String::as_str);
        if requested_names.is_empty() && generated_adapter.is_none() {
            crate::report::daemon_line("Everything already up to date.", false);
            if let Some(operation) = crate::operation::active(&operation_id) {
                operation
                    .emit(None, "unchanged", "Everything already up to date.")
                    .await;
            }
            return Ok(MutationOutcome::from_operations(
                OpStatus::Ok,
                false,
                primary,
                Some(&requested),
                None,
                std::iter::empty::<&OpResult>(),
            ));
        }
        overlay.begin(&requested_names);
        let (roots, all_explicit_exact_unchanged) = update_roots(&compose, &asked)?;

        // What it names. Below, also what it moves with them.
        let mut named: BTreeSet<String> = requested_names.iter().cloned().collect();
        if all_explicit_exact_unchanged && !roots.is_empty() {
            let graphs = crate::lockfile::graphs(&compose).unwrap_or_default();
            let moved = roots.iter().filter_map(|root| graphs.get(&root.key));
            named.extend(moved.flatten().cloned());
            let version = primary.and_then(|primary| {
                compose
                    .containers
                    .get(primary)
                    .and_then(|container| container.version.clone())
            });
            // A retry finishes what a failed rebuild left (spec 5.3). Not while staging: that
            // would rebuild and restart on the engine about to be replaced.
            if !staging
                && let Some(outcome) = Box::pin(self.finish_pending_rebuilds(
                    path,
                    "update",
                    &operation_id,
                    primary,
                    &requested,
                    version.clone(),
                    &named,
                ))
                .await?
            {
                return Ok(outcome);
            }
            report_unchanged(path, &operation_id, &requested_names, UP_TO_DATE).await;
            return Ok(MutationOutcome::from_operations(
                OpStatus::Ok,
                false,
                primary,
                Some(&requested),
                version,
                std::iter::empty::<&OpResult>(),
            ));
        }

        for worker in &requested_names {
            crate::report::update_status(
                path,
                &operation_id,
                worker,
                "Resolving dependencies",
                false,
            );
            if let Some(operation) = crate::operation::active(&operation_id) {
                operation
                    .emit(Some(worker), "resolving", "Resolving dependencies")
                    .await;
            }
        }
        let ResolvedUpdate {
            edited,
            current,
            mut prepared,
            planned,
            yaml_changed,
            package_changed,
            topology_changed,
            changed_versions,
            ..
        } = self
            .resolve_update(
                path,
                &text,
                &compose,
                workers,
                previous_graphs,
                generated_adapter.as_ref(),
                &roots,
                Some(&operation_id),
            )
            .await?;
        let operation = crate::operation::active(&operation_id);
        let package_cache = crate::state::StateStore::package_cache()?;
        for (worker, (from, to)) in &changed_versions {
            let detail = version_message("Updating", from.as_deref(), to);
            crate::report::update_status(path, &operation_id, worker, &detail, false);
            if let Some(operation) = crate::operation::active(&operation_id) {
                operation.emit(Some(worker), "updating", detail).await;
            }
        }
        let acquired = self
            .prepare(
                &operation_id,
                crate::operation::reporting_downloads(
                    operation.clone(),
                    prepared.install(&package_cache),
                ),
            )
            .await
            .and_then(|result| result);
        if let Err(error) = acquired {
            // A staging's rows are settled by its guard: the engine update
            // prints the cause once, and a cancelled one leaves them cancelled.
            if !staging {
                for (worker, (from, to)) in &changed_versions {
                    let detail = format!(
                        "{}: {error}",
                        version_message("Update failed", from.as_deref(), to)
                    );
                    crate::report::update_failed(path, &operation_id, worker, &detail);
                    if let Some(operation) = crate::operation::active(&operation_id) {
                        operation.emit(Some(worker), "failed", detail).await;
                    }
                }
            }
            return Err(error);
        }
        let version = primary
            .and_then(|primary| prepared.resolved_version(primary))
            .map(str::to_string);
        named.extend(planned.iter().chain(&generated_adapter).cloned());

        if !yaml_changed && !prepared.changed() {
            // A retry finishes what a failed rebuild left (spec 5.3), but not while staging.
            if !staging
                && let Some(outcome) = Box::pin(self.finish_pending_rebuilds(
                    path,
                    "update",
                    &operation_id,
                    primary,
                    &requested,
                    version.clone(),
                    &named,
                ))
                .await?
            {
                return Ok(outcome);
            }
            if requested_names.is_empty() {
                crate::report::daemon_line("Everything already up to date.", false);
                if let Some(operation) = crate::operation::active(&operation_id) {
                    operation
                        .emit(None, "unchanged", "Everything already up to date.")
                        .await;
                }
            }
            report_unchanged(path, &operation_id, &requested_names, UP_TO_DATE).await;
            return Ok(MutationOutcome::from_operations(
                OpStatus::Ok,
                false,
                primary,
                Some(&requested),
                version,
                std::iter::empty::<&OpResult>(),
            ));
        }

        self.prepare(&operation_id, std::future::ready(())).await?;
        // While the file is as it was: the project, or the daemon, restarts below.
        self.check_start(&current)?;
        if let Some(stage) = stage {
            // The engine update writes and restarts these, and reports how that
            // ends; here they are only prepared. Every row this update opened
            // is settled, dependencies moving with it included.
            for (worker, (from, to)) in &changed_versions {
                let detail = version_message(PREPARED, from.as_deref(), to);
                crate::report::update_status(path, &operation_id, worker, &detail, true);
            }
            for worker in requested_names
                .iter()
                .filter(|worker| !changed_versions.contains_key(*worker))
            {
                crate::report::update_status(path, &operation_id, worker, UP_TO_DATE, true);
            }
            *stage = Some(StagedUpdate {
                path: path.to_path_buf(),
                text,
                edited,
                prepared,
                changed_versions,
            });
            return Ok(MutationOutcome::from_operations(
                OpStatus::Ok,
                true,
                primary,
                Some(&requested),
                version,
                std::iter::empty::<&OpResult>(),
            ));
        }
        // The project restarts below, and takes the rest, once each new package is built.
        let restarts = package_changed || topology_changed;
        let builds: Vec<String> = changed_versions.keys().cloned().collect();
        let keep = self.left_alone(path, &current, &builds).await;
        crate::lifecycle::materialize_packages(path, &package_cache, &prepared, &keep).await?;
        persist_mutation(path, &text, &edited, &prepared)?;

        if !restarts {
            if let Some(outcome) = Box::pin(self.finish_pending_rebuilds(
                path,
                "update",
                &operation_id,
                primary,
                &requested,
                version.clone(),
                &named,
            ))
            .await?
            {
                return Ok(outcome);
            }
            if let Some(project) = self.loaded_project(path).await {
                project.adopt_updated_selectors(&current, &planned).await;
            }
            report_unchanged(path, &operation_id, &requested_names, UP_TO_DATE).await;
            return Ok(MutationOutcome::from_operations(
                OpStatus::Ok,
                true,
                primary,
                Some(&requested),
                version,
                std::iter::empty::<&OpResult>(),
            ));
        }

        // Spec 5.3: what changed package is rebuilt while it still runs. A build that fails leaves
        // the project running as it is, on its old builds: the restart below would stop it.
        let mut built = Vec::new();
        if let Some(project) = self.loaded_project(path).await {
            let gone = compose.containers.keys();
            let gone = gone.filter(|key| !current.containers.contains_key(*key));
            project.drop_after_rebuilds(gone.cloned()).await;
            let rebuilt = Box::pin(self.rebuild_changed_packages(
                &project,
                &current,
                &builds,
                "update",
                &operation_id,
                &[],
            ))
            .await?;
            if !rebuilt.failed.is_empty() {
                for (worker, error) in &rebuilt.failed {
                    crate::report::update_failed(path, &operation_id, worker, &error.to_string());
                    if let Some(operation) = crate::operation::active(&operation_id) {
                        operation
                            .emit(Some(worker), "failed", error.to_string())
                            .await;
                    }
                }
                let results = Self::rebuild_failures(&rebuilt.failed, &operation_id);
                return Ok(MutationOutcome::from_operations(
                    OpStatus::Failed,
                    true,
                    primary,
                    Some(&requested),
                    version,
                    results.iter(),
                ));
            }
            built = rebuilt.built;
        }

        // The whole project, not just this container, and deliberately so. A
        // cached project is the file as it was read, so the new version is only
        // picked up once the project is dropped and re-read — and dropping it
        // while its other children run would leave them supervised by nothing.
        // `compose::restart worker=` is the surgical one; this is the safe one.
        let plan = match self.plan_restart(path, &operation_id).await {
            Ok(plan) => plan,
            // As after a cancel of the rebuilds: the files are the new ones, and nothing restarts.
            Err(error) => {
                if let Some(project) = self.loaded_project(path).await {
                    project.hold_unbuilt(&current, &builds).await;
                }
                return Err(match error {
                    ComposeError::OperationCancelled { .. } if !built.is_empty() => {
                        ComposeError::RebuildCancelled {
                            operation_id,
                            operation: "update".to_string(),
                            rebuilt: built,
                        }
                    }
                    error => error,
                });
            }
        };
        let (down, up) = self.restart_project(path, plan, &operation_id).await?;
        finish_updated_workers(
            path,
            &operation_id,
            &requested_names,
            &changed_versions,
            &up,
        )
        .await;
        Ok(MutationOutcome::from_operations(
            up.status,
            true,
            primary,
            Some(&requested),
            version,
            [&down, &up].into_iter(),
        ))
    }

    /// Removes declared workers and reconciles the running project once.
    ///
    /// Dependency edges pointing at removed workers are deleted with them.
    /// The edited declaration is fully validated before the file or any
    /// process changes. Only the removed containers stop; normal idempotent
    /// `up` then starts anything else that was already missing.
    ///
    /// The VM of a removed VM container is destroyed, and keeps its data unless `prune` (spec
    /// 8.2).
    pub async fn remove(
        &self,
        file: Option<&Path>,
        workers: &[String],
        operation_id: String,
        prune: bool,
    ) -> Result<MutationOutcome> {
        if workers.is_empty() {
            return Err(ComposeError::InvalidWorkerSpec {
                spec: String::new(),
                reason: "no worker was named. Pass one or more worker=<name> arguments".to_string(),
            });
        }
        let workers = workers
            .iter()
            .map(|worker| {
                let worker = worker.trim();
                if worker.is_empty() {
                    return Err(ComposeError::InvalidWorkerSpec {
                        spec: worker.to_string(),
                        reason: "worker names cannot be blank".to_string(),
                    });
                }
                Ok(worker.to_string())
            })
            .collect::<Result<Vec<_>>>()?;

        let path = self.resolve_file(file).await?;

        let path = path.as_path();
        let _mutation = self
            .prepare(
                &operation_id,
                self.lock_mutation(path, "compose::remove", &operation_id),
            )
            .await?;
        let text = std::fs::read_to_string(path).map_err(|source| ComposeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        self.validate_engine_policy_text(path, &text)?;
        let requested = workers.iter().map(String::as_str).collect::<BTreeSet<_>>();
        let mut before = crate::ComposeFile::parse_as_loaded(&text, path)?;
        crate::lockfile::attach(&mut before)?;
        // As in an add.
        let allow_remove = !crate::sandbox::no_vm()
            && !crate::sandbox::needs(&before, &self.project_namespace(&before)).is_empty();
        let mut removal_order = removal_order(&before, &requested)?;
        for worker in &workers {
            if !before.containers.contains_key(worker) {
                return Err(ComposeError::UnknownContainer {
                    container: worker.to_string(),
                });
            }
        }
        // Process stop order remains dependents-first. Text removal is one
        // atomic batch, since YAML aliases need not be start_after edges.
        let edit_order: Vec<&str> = removal_order.iter().map(String::as_str).collect();
        let mut edited = crate::edit::remove_containers(&text, &edit_order)?;

        let mut current = crate::ComposeFile::parse_as_loaded(&edited, path)?;
        self.engine_policy.validate_project(&current)?;
        let namespace = self.project_namespace(&current);
        crate::manifest::validate_offline(&current, &namespace)?;
        let mut prepared = self
            .prepare(
                &operation_id,
                crate::lockfile::prepare_metadata(&mut current, &BTreeSet::new()),
            )
            .await??;
        let adapter = self
            .prepare(
                &operation_id,
                crate::sandbox::apply_adapter_change(
                    path,
                    &mut edited,
                    &mut current,
                    &namespace,
                    &mut prepared,
                    &mut BTreeSet::new(),
                    &mut BTreeMap::new(),
                    false,
                    allow_remove,
                ),
            )
            .await??;
        // Stopped after the VMs that went before it, and before what it starts after: ordered
        // with everything removed.
        if let Some(crate::sandbox::AdapterChange::Remove(key)) = adapter {
            removal_order = removal_order_with(&before, &requested, &key)?;
        }

        // All names, dependency edits, metadata and adapter changes validated under mutation.
        // Builds release mutation before scripts, so stopping their slots cannot deadlock here.
        let gate = self.build_gate(path).await;
        let _builds_stopping = gate
            .stop(Some(removal_order.iter().cloned().collect()))
            .await;
        let mut _stopping = Vec::with_capacity(removal_order.len());
        for worker in &removal_order {
            _stopping.push(crate::build_step::stop(path, worker).await);
        }

        // Claim or load the old project before replacing the file: cleanup of
        // the removed container needs its old scripts and environment.
        let project = self.project(path).await?;
        self.prepare(&operation_id, std::future::ready(())).await?;
        persist_mutation(path, &text, &edited, &prepared)?;

        let after = current.clone();
        let (stopped, up) = project
            .reconcile_removals(current, &removal_order, operation_id, prune)
            .await;
        // Its `.iii/workers/<container>/` goes with its lock entry once it is stopped and its VM
        // destroyed (spec 3.3).
        self.prune_removed(path, &after, &prepared).await;
        let status = if up.status == OpStatus::Failed
            || stopped
                .iter()
                .any(|result| result.status == OpStatus::Failed)
        {
            OpStatus::Failed
        } else {
            OpStatus::Ok
        };
        let operations = stopped.iter().chain(std::iter::once(&up));
        Ok(MutationOutcome::from_operations(
            status,
            true,
            workers.first().map(String::as_str),
            Some(&workers),
            None,
            operations,
        ))
    }

    /// Stops a project and starts it again, or bounces one container of it.
    ///
    /// Named, the container is the only thing that stops and starts: not what
    /// it depends on, and not what depends on it. Compose could restart the
    /// dependents to hide the drop, but which of them tolerate one is the
    /// operator's knowledge, not compose's.
    ///
    /// Whole-project is down then up, and nothing cleverer yet: no rolling
    /// restart, no keeping what did not change. It is the shape every later
    /// refinement will be measured against, so it is worth having plainly
    /// first.
    pub async fn restart(
        &self,
        file: Option<&Path>,
        container: Option<&str>,
        operation_id: String,
    ) -> Result<MutationOutcome> {
        let path = self.resolve_file(file).await?;
        let path = path.as_path();
        self.validate_engine_policy_file(path)?;
        if let Some(key) = container {
            let _mutation = self
                .prepare(
                    &operation_id,
                    self.lock_mutation(path, "compose::restart", &operation_id),
                )
                .await?;
            let (project, declared, _) = self
                .prepare_declared_project(
                    path,
                    false,
                    Takes::Nothing,
                    &self.cancellation(&operation_id),
                )
                .await?;
            project.check_held(key).await?;
            // iii fx: an author that left `fx.trust.authors` counts no more from this start on.
            project.adopt_trusted_authors(&declared, key).await;
            let operation = crate::operation::active(&operation_id);
            let result = project.restart_one(key, operation_id).await;
            for worker in project.with_outdated_trust().await {
                crate::fx::trust::warn_outdated(&worker, operation.as_deref()).await;
            }
            return Ok(MutationOutcome::from_operations(
                result.status,
                result.changed,
                Some(key),
                None,
                None,
                std::iter::once(&result),
            ));
        }

        let _mutation = self
            .prepare(
                &operation_id,
                self.lock_mutation(path, "compose::restart", &operation_id),
            )
            .await?;
        let plan = self.plan_restart(path, &operation_id).await?;
        let (down, up) = self.restart_project(path, plan, &operation_id).await?;
        Ok(MutationOutcome::from_operations(
            up.status,
            down.changed || up.changed,
            None,
            None,
            None,
            [&down, &up].into_iter(),
        ))
    }

    /// What [`Self::restart_project`] starts, made while everything still runs: a file that cannot
    /// start, or a package that cannot be fetched, stops nothing.
    async fn plan_restart(&self, path: &Path, operation_id: &str) -> Result<StartPlan> {
        let plan = Box::pin(self.plan_start(path, false, Takes::Nothing));
        self.prepare(operation_id, crate::report::in_project_scope(path, plan))
            .await?
    }

    /// The two halves of a restart, with the project re-read between them.
    ///
    /// Dropped from the cache only once its children are stopped: the entry
    /// owns their handles, and forgetting it while they run would leave them
    /// supervised by nothing. Re-reading is the point — a project is held as
    /// its file was when it was first loaded, so without this a restart would
    /// start exactly what was already running and report success.
    /// The caller holds the compose file's mutation lock.
    async fn restart_project(
        &self,
        path: &Path,
        plan: StartPlan,
        operation_id: &str,
    ) -> Result<(OpResult, OpResult)> {
        let gate = self.build_gate(path).await;
        let _stopping = gate.stop(None).await;
        // `compose::status` waits for the whole restart, as for one change that holds the
        // project: it never shows the `stopped` between the stop and the start.
        let (_, entry) = self.mutation_lock(path).await;
        let _restarting = entry.restart.write().await;
        let project = self.project(path).await?;
        let down = project.down(None, format!("{operation_id}-down")).await;
        self.forget(path).await;
        // Once down has completed, operation cancellation must not strand the
        // project. Finish its replacement, but still honor process shutdown.
        let shutdown = self.shutdown.signal();
        let project = if StartPlan::read(path).is_ok_and(|now| now == plan.read) {
            let placed = Box::pin(self.place_start(path, plan, Takes::Nothing));
            let placed = shutdown.run(crate::report::in_project_scope(path, placed));
            let placed = placed
                .await
                .ok_or_else(|| ComposeError::OperationCancelled {
                    operation_id: "prepare-start".to_string(),
                })??;
            placed.0.0
        } else {
            // A person changed the file or the lock meanwhile.
            self.prepare_start_project(path, false, &shutdown).await?
        };
        // iii fx: a worker whose sealed stop `down` did not confirm, and what starts after it, stay
        // stopped.
        let up = project
            .up_after_down(None, &down, format!("{operation_id}-up"))
            .await;
        Ok((down, up))
    }

    /// Drops a project from the cache, so the next call re-reads its file.
    ///
    /// Only safe once the project is stopped: the cached entry owns the child
    /// handles, and forgetting it while they run would leave them supervised by
    /// nothing.
    async fn forget(&self, file: &Path) {
        let key = canonical_compose_file(file);
        self.projects.lock().await.remove(&key);
    }

    /// The mutation lock of one canonical compose-file path.
    async fn mutation_lock(&self, file: &Path) -> (PathBuf, Arc<MutationLock>) {
        let key = canonical_compose_file(file);
        let mut mutations = self.mutations.lock().await;
        let entry = Arc::clone(mutations.entry(key.clone()).or_default());
        (key, entry)
    }

    /// Acquires the mutation lock for one canonical compose-file path, for `kind` (the compose
    /// function, such as `compose::update`) running as `operation_id`.
    async fn lock_mutation(
        &self,
        file: &Path,
        kind: &'static str,
        operation_id: &str,
    ) -> MutationGuard {
        let (_, entry) = self.mutation_lock(file).await;
        let held = Arc::clone(&entry.lock).lock_owned().await;
        *entry
            .holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((kind, operation_id.to_string()));
        crate::report::mutation_begin(file);
        MutationGuard { entry, _held: held }
    }

    /// Every project's mutation lock, taken now or not at all: an engine update holds them all
    /// until its restart, and refuses to start behind another edit, naming it.
    pub(crate) async fn try_lock_every_mutation(
        &self,
        owner: &Path,
    ) -> Result<Vec<tokio::sync::OwnedMutexGuard<()>>> {
        let mut files = self.project_files().await;
        files.push(owner.to_path_buf());
        let mut guards = Vec::new();
        for file in files {
            let (key, entry) = self.mutation_lock(&file).await;
            if guards
                .iter()
                .any(|(held, _): &(PathBuf, tokio::sync::OwnedMutexGuard<()>)| *held == key)
            {
                continue;
            }
            match Arc::clone(&entry.lock).try_lock_owned() {
                Ok(guard) => guards.push((key, guard)),
                Err(_) => {
                    return Err(ComposeError::MutationInProgress {
                        path: key,
                        holder: self.mutation_holder(&entry).await,
                    });
                }
            }
        }
        Ok(guards.into_iter().map(|(_, guard)| guard).collect())
    }

    /// What holds `entry`, when it is known: its operation id only when a client can follow
    /// it (an `up`, `down` or `restart` called without a progress stream has none).
    async fn mutation_holder(&self, entry: &MutationLock) -> Option<crate::error::MutationHolder> {
        let (kind, operation_id) = entry
            .holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let followable = self.operations.get(&operation_id).await.is_some();
        Some(crate::error::MutationHolder {
            kind,
            operation_id: followable.then_some(operation_id),
        })
    }

    pub(crate) fn engine_policy(&self) -> &EnginePolicy {
        &self.engine_policy
    }

    pub(crate) fn latest_releases(&self) -> &crate::engine_update::LatestReleases {
        &self.latest_releases
    }

    /// Marks an engine update as running, or no longer; `false` when one already was. No longer
    /// running, it forgets the update's operation.
    pub(crate) fn set_engine_update_running(&self, running: bool) -> bool {
        let changed = self
            .engine_update_running
            .send_if_modified(|state| std::mem::replace(state, running) != running);
        if !running {
            *self
                .engine_update_operation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        changed
    }

    /// Names the running engine update's operation, which the refusals name from now on.
    pub(crate) fn name_engine_update(&self, operation_id: &str) {
        *self
            .engine_update_operation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(operation_id.to_string());
    }

    /// The refusal of a change while an engine update runs: names the update's operation once
    /// it has one (not yet while the update is still being accepted).
    pub(crate) fn engine_update_running(&self) -> ComposeError {
        ComposeError::EngineUpdateRunning {
            operation_id: self
                .engine_update_operation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }

    /// `ENGINE_UPDATE_RUNNING` while an engine update runs.
    pub(crate) fn refuse_during_engine_update(&self) -> Result<()> {
        if *self.engine_update_running.borrow() {
            return Err(self.engine_update_running());
        }
        Ok(())
    }

    /// Spec 5.3 for an `operation` (`add` or `update`) that changed packages: rebuilds `keys` while
    /// they run on their old build. A cancel of the operation builds nothing more and restarts
    /// nothing (`OPERATION_CANCELLED`), naming what it already rebuilt. Each failure says that the
    /// file and the lock already name the new version and how to finish, naming for an update the
    /// rebuilt containers its failure leaves without their restart. A VM of `cascaded` goes down
    /// with its adapter, which this operation restarts, so its failure says it could not stay on
    /// its old build.
    async fn rebuild_changed_packages(
        &self,
        project: &Project,
        file: &ComposeFile,
        keys: &[String],
        operation: &str,
        operation_id: &str,
        cascaded: &[String],
    ) -> Result<crate::lifecycle::Rebuilt> {
        let cancel = self.cancellation(operation_id);
        let mut rebuilt =
            Box::pin(project.rebuild_changed(file, keys, operation_id, &cancel)).await;
        // An update restarts nothing once one of its builds failed, as a cancel does.
        if rebuilt.cancelled || (operation == "update" && !rebuilt.failed.is_empty()) {
            project.hold_unbuilt(file, keys).await;
        } else {
            let failed: Vec<String> = rebuilt.failed.iter().map(|(key, _)| key.clone()).collect();
            project.hold_unbuilt(file, &failed).await;
        }
        if rebuilt.cancelled {
            if rebuilt.built.is_empty() {
                return Err(ComposeError::OperationCancelled {
                    operation_id: operation_id.to_string(),
                });
            }
            return Err(ComposeError::RebuildCancelled {
                operation_id: operation_id.to_string(),
                operation: operation.to_string(),
                rebuilt: rebuilt.built,
            });
        }
        let waiting = (operation == "update" && !rebuilt.failed.is_empty())
            .then(|| rebuilt.built.join(", "))
            .filter(|built| !built.is_empty());
        for (key, error) in &mut rebuilt.failed {
            let (code, message) = match &*error {
                ComposeError::BuildFailed { code, message, .. } => (code.clone(), message.clone()),
                other => (other.code().to_string(), other.to_string()),
            };
            let mut retry = rebuild_retry(operation, cascaded.contains(key));
            if let Some(waiting) = &waiting {
                retry.push_str(&format!(
                    " Rebuilt, and not restarted because of it: {waiting}."
                ));
            }
            *error = ComposeError::PackageRebuildFailed {
                container: key.clone(),
                code,
                message,
                retry,
            };
            crate::report::daemon_line(&error.to_string(), true);
        }
        Ok(rebuilt)
    }

    /// The outcome of an add or update whose rebuilds failed: one `BUILD_FAILED` per container.
    fn rebuild_failures(failed: &[(String, ComposeError)], operation_id: &str) -> Vec<OpResult> {
        failed
            .iter()
            .map(|(key, error)| {
                crate::lifecycle::failed_op(format!("{operation_id}-build-{key}"), Some(key), error)
            })
            .collect()
    }

    /// An add or update of `named` that changes no package in the file and the lock, but `named` do
    /// not run what the file says: after an edit by hand, or after a rebuild that failed or was
    /// cancelled ([`Project::pending_rebuilds`]). They are rebuilt when their package changed, then
    /// restarted: an update restarts them once every rebuild succeeded, an add those whose rebuild
    /// did. A worker that a failed rebuild left down starts too. Then the dependencies end that the
    /// failed update took out of the file. `None` when nothing is left to finish. The caller holds
    /// the mutation lock.
    #[allow(clippy::too_many_arguments)]
    async fn finish_pending_rebuilds(
        &self,
        path: &Path,
        operation: &str,
        operation_id: &str,
        primary: Option<&str>,
        requested: &[String],
        version: Option<String>,
        named: &BTreeSet<String>,
    ) -> Result<Option<MutationOutcome>> {
        let Some(project) = self.loaded_project(path).await else {
            return Ok(None);
        };
        let mut current = ComposeFile::load(path)?;
        crate::lockfile::attach(&mut current)?;
        let running = project.running().await;
        let mut pending = project.pending_rebuilds(&current).await;
        pending.retain(|key| named.contains(key) || !running.contains(key));
        for key in project.outdated(&current).await {
            if named.contains(&key) && !pending.contains(&key) {
                pending.push(key);
            }
        }
        // One that does not run gets its files too: the answer names a version that can start.
        let packages = crate::registry::read_project_packages(&current.base_dir);
        let packages = packages.ok().flatten();
        let unplaced = |key: &String| {
            let Some(container) = current.containers.get(key) else {
                return false;
            };
            let platform = crate::vm_binary::platform(container);
            let installed = container.resolved_package.as_ref().and_then(|package| {
                crate::registry::installed_artifact(packages.as_ref(), key, package, platform)
            });
            installed.is_none()
                && matches!(
                    container.worker,
                    crate::config::WorkerSource::Package { .. }
                )
        };
        let mut stopped = named.difference(&running);
        if pending.is_empty() && !stopped.any(unplaced) {
            return Ok(None);
        }
        if !pending.is_empty() {
            crate::report::daemon_line(
                &format!(
                    "{}: not yet running what the file says; finishing the {operation}",
                    pending.join(", ")
                ),
                false,
            );
        }
        // An edit by hand of an exact version is not in the lock yet.
        let prepared = self.prepare(operation_id, async {
            let package_cache = crate::state::StateStore::package_cache()?;
            let lock = crate::lockfile::prepare_metadata(&mut current, &BTreeSet::new()).await?;
            // Refused while they still run: only an `up` writes into the file how these start.
            let unwritten = |key: &&String| {
                let container = current.containers.get(*key);
                container.is_some_and(|one| crate::sandbox::migration_due(&current, one))
            };
            if let Some(container) = pending.iter().find(unwritten) {
                return Err(ComposeError::VmScriptsNotWritten {
                    container: container.clone(),
                });
            }
            self.check_start(&current)?;
            let keep = project.left_alone(&current, &pending).await;
            crate::lifecycle::materialize_packages(path, &package_cache, &lock, &keep).await?;
            lock.write_if_changed()?;
            Ok(lock)
        });
        let lock = prepared.await??;
        if pending.is_empty() {
            return Ok(None);
        }
        let cascaded = project.vms_restarting_with(&pending).await;
        let rebuilt = Box::pin(self.rebuild_changed_packages(
            &project,
            &current,
            &pending,
            operation,
            operation_id,
            &cascaded,
        ))
        .await?;
        let unbuilt = Self::rebuild_failures(&rebuilt.failed, operation_id);
        let restart: Vec<String> = pending
            .into_iter()
            .filter(|key| !rebuilt.failed.iter().any(|(failed, _)| failed == key))
            .collect();
        if (operation == "update" && !unbuilt.is_empty()) || restart.is_empty() {
            return Ok(Some(MutationOutcome::from_operations(
                OpStatus::Failed,
                false,
                primary,
                Some(requested),
                version,
                unbuilt.iter(),
            )));
        }
        let declared = current.clone();
        let (restarted, up, interrupted) =
            Box::pin(project.reconcile_file(current, &restart, operation_id.to_string())).await;
        if interrupted {
            return Err(ComposeError::OperationCancelled {
                operation_id: operation_id.to_string(),
            });
        }
        let mut results = unbuilt;
        results.extend(restarted);
        results.push(up);
        let failed =
            |results: &[OpResult]| results.iter().any(|one| one.status == OpStatus::Failed);
        let dropped = project.dropped(&declared).await;
        // A worker that still runs its old build can need them.
        let all_rebuilt = project.pending_rebuilds(&declared).await.is_empty();
        if all_rebuilt && !dropped.is_empty() && !failed(&results) {
            let id = format!("{operation_id}-dropped");
            let ended = project.reconcile_removals(declared.clone(), &dropped, id, false);
            let (stopped, up) = Box::pin(ended).await;
            self.prune_removed(path, &declared, &lock).await;
            results.extend(stopped);
            results.push(up);
        }
        let status = match failed(&results) {
            true => OpStatus::Failed,
            false => OpStatus::Ok,
        };
        Ok(Some(MutationOutcome::from_operations(
            status,
            true,
            primary,
            Some(requested),
            version,
            results.iter(),
        )))
    }

    /// An add of workers the file already declares, retried after one of them failed to start or
    /// was stopped: the requested workers that do not run start, with the workers they depend on,
    /// as `compose::up container=<key>` starts each, and the outcome is theirs. Adding a worker asks
    /// for it to run: answering that nothing changed would leave it down. `None` when every
    /// requested worker already runs. The caller holds the mutation lock.
    ///
    /// They start in one plan, as one `compose::up` of several containers would: the progress
    /// counts each once, a required worker that fails stops the starts not yet begun and rolls
    /// back what this start began, and so does a cancel.
    async fn start_requested_not_running(
        &self,
        path: &Path,
        operation_id: &str,
        primary: &str,
        requested: &[String],
        version: Option<String>,
    ) -> Result<Option<MutationOutcome>> {
        let cancelled = || ComposeError::OperationCancelled {
            operation_id: operation_id.to_string(),
        };
        // Waited through: `is_running` waits for the project, which a crash restart holds until
        // it ends, and a cancel of the add should not wait for that.
        let shutdown = self.cancellation(operation_id);
        let loaded = shutdown
            .run(self.loaded_project(path))
            .await
            .ok_or_else(cancelled)?;
        let mut not_running = Vec::new();
        for key in requested {
            let running = match &loaded {
                Some(project) => shutdown
                    .run(project.is_running(key))
                    .await
                    .ok_or_else(cancelled)?,
                None => false,
            };
            if !running && !not_running.contains(key) {
                not_running.push(key.clone());
            }
        }
        if not_running.is_empty() {
            return Ok(None);
        }
        crate::report::daemon_line(
            &format!(
                "{}: declared but not running; starting as compose::up would",
                not_running.join(", ")
            ),
            false,
        );
        // The preparation `compose::up container=<key>` makes, the whole file's: its packages, its
        // sandbox migration and adapter, and the lock the loaded project holds. The add has just
        // resolved and installed the whole file's packages too, so a broken one failed it already.
        // On top, this loads the project when it is not loaded and puts back a package gone from
        // the cache; like `compose::up`, the outcome counts none of that as a change.
        let prepared = self
            .prepare_declared_project(path, false, Takes::Stopped, &shutdown)
            .await;
        if shutdown.requested() {
            return Err(cancelled());
        }
        let (project, declared, _) = prepared?;
        project.hold(declared).await;
        crate::report::containers_starting();
        let Some(up) = project
            .up_targets_until_shutdown(&not_running, format!("{operation_id}-up"), shutdown)
            .await
        else {
            return Err(cancelled());
        };
        // A start that failed still changed the project: it ran what the worker's start runs up to
        // the failure (its build, its `pre_run` hook, its process) and recorded the failure.
        let changed = up.changed
            || up
                .containers
                .iter()
                .any(|result| result.state == crate::state::ChildStatus::Failed);
        Ok(Some(MutationOutcome::from_operations(
            up.status,
            changed,
            Some(primary),
            Some(requested),
            version,
            std::iter::once(&up),
        )))
    }

    /// The build gate of the project `file` names.
    async fn build_gate(&self, file: &Path) -> Arc<BuildGate> {
        let key = canonical_compose_file(file);
        Arc::clone(self.builds.lock().await.entry(key).or_default())
    }

    async fn prospective_build_scope(
        &self,
        path: &Path,
        compose: &ComposeFile,
        worker: Option<&str>,
    ) -> Result<BTreeSet<String>> {
        let loaded = match self.loaded_project(path).await {
            Some(project) => match project.build_plan(worker).await {
                Ok(plan) => Some(plan),
                Err(ComposeError::UnknownContainer { .. }) => None,
                Err(error) => return Err(error),
            },
            None => None,
        };
        let mut scope = match build_scope(compose, worker) {
            Ok(scope) => scope,
            Err(ComposeError::UnknownContainer { .. }) if loaded.is_some() => BTreeSet::new(),
            Err(error) => return Err(error),
        };
        if let Some(plan) = loaded {
            scope.extend(plan.scope());
        }
        Ok(scope)
    }

    async fn teardown_scope(
        &self,
        path: &Path,
        target: Option<&str>,
    ) -> Result<Option<BTreeSet<String>>> {
        let Some(target) = target else {
            return Ok(None);
        };
        if let Some(project) = self.loaded_project(path).await {
            match project.down_scope(target).await {
                Ok(scope) => return Ok(Some(scope)),
                // Preparation may be introducing this target to the retained project.
                Err(ComposeError::UnknownContainer { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        let file = ComposeFile::load(path)?;
        down_scope(&file, Some(target))
    }

    /// The containers `compose::build` would build: `worker`, or each that declares a
    /// `scripts.build` or that the explicit VM mode will give one (spec 7.4). Read-only, for the
    /// `requested` of its accepted answer.
    pub async fn build_targets(
        &self,
        file: Option<&Path>,
        worker: Option<&str>,
    ) -> Result<Vec<String>> {
        let path = self.resolve_file(file).await?;
        let mut compose = ComposeFile::load(&path)?;
        let _ = crate::lockfile::attach(&mut compose);
        if let Some(worker) = worker {
            return match compose.containers.contains_key(worker) {
                true => Ok(vec![worker.to_string()]),
                false => Err(ComposeError::UnknownContainer {
                    container: worker.to_string(),
                }),
            };
        }
        Ok(compose
            .containers
            .iter()
            .filter(|(_, container)| {
                container.scripts.build.is_some()
                    || crate::sandbox::migration_due(&compose, container)
            })
            .map(|(key, _)| key.clone())
            .collect())
    }

    /// `compose::build` (spec 7.4): prepares the explicit VM mode (spec 7.3) under mutation,
    /// then runs scripts outside that lock, restarting no built container.
    /// `compose::cancel` of `operation_id`, or a `down`, stops them.
    pub async fn build(
        &self,
        file: Option<&Path>,
        worker: Option<&str>,
        operation_id: String,
    ) -> Result<crate::lifecycle::BuildRun> {
        let path = self.resolve_file(file).await?;
        let path = path.as_path();
        self.validate_engine_policy_file(path)?;
        let gate = self.build_gate(path).await;
        let mut compose = ComposeFile::load(path)?;
        crate::lockfile::attach(&mut compose)?;
        let (registered, signal) = gate.register(
            &operation_id,
            self.prospective_build_scope(path, &compose, worker).await?,
        );
        let cancel = self.cancellation(&operation_id).or(signal);
        let cancelled = || ComposeError::OperationCancelled {
            operation_id: operation_id.clone(),
        };
        // Admission covers queued callers as well as active preparation and scripts.
        let (project, plan) = {
            let _mutation = cancel
                .run(self.lock_mutation(path, "compose::build", &operation_id))
                .await
                .ok_or_else(cancelled)?;
            let mut current = ComposeFile::load(path)?;
            crate::lockfile::attach(&mut current)?;
            registered.set_scope(self.prospective_build_scope(path, &current, worker).await?);
            if cancel.requested() {
                return Err(cancelled());
            }
            let project = self
                .prepare_start_project(path, false, &cancel)
                .await
                .map_err(|error| {
                    if cancel.requested() {
                        cancelled()
                    } else {
                        error
                    }
                })?;
            // Freeze execution and cancellation scope from the same retained declaration.
            let plan = project.build_plan(worker).await?;
            registered.set_scope(plan.scope());
            if cancel.requested() {
                return Err(cancelled());
            }
            (project, plan)
        };
        // A long-running script must not prevent validation of remove or unrelated down.
        crate::report::in_project_scope(path, project.build_prepared(plan, &operation_id, &cancel))
            .await
    }

    /// Takes a project down. A `compose::build` running on it is cancelled first (spec 7.4).
    pub async fn down(
        &self,
        file: Option<&Path>,
        container: Option<&str>,
        operation_id: String,
    ) -> Result<OpResult> {
        self.stop_containers(file, container, false, operation_id)
            .await
    }

    /// `down` of one container that leaves those starting after it running, and cancels no build.
    pub async fn down_alone(
        &self,
        file: Option<&Path>,
        container: &str,
        operation_id: String,
    ) -> Result<OpResult> {
        self.stop_containers(file, Some(container), true, operation_id)
            .await
    }

    async fn stop_containers(
        &self,
        file: Option<&Path>,
        container: Option<&str>,
        alone: bool,
        operation_id: String,
    ) -> Result<OpResult> {
        let path = self.resolve_file(file).await?;
        let path = path.as_path();
        let gate = self.build_gate(path).await;
        // Alone, it cancels no build: the build of what starts after it goes on as that worker
        // does, and has this one in its scope, as a dependency.
        let only = |scope: Option<BTreeSet<String>>| match alone {
            true => Some(BTreeSet::new()),
            false => scope,
        };
        let scope = only(self.teardown_scope(path, container).await?);
        // Known resources must stop even if the operator's current YAML or lock is invalid.
        // Close admission before waiting for mutation: preparation may own a new adapter.
        let admitted = async {
            let stopping = gate.stop(scope).await;
            (
                stopping,
                self.lock_mutation(path, "compose::down", &operation_id)
                    .await,
            )
        };
        // A `down` its caller follows (`iii call` with a stream) runs as an operation the caller
        // can cancel: checked before any build is stopped, and while it waits for the mutation
        // lock. Once it holds the lock, the teardown finishes, as every other `down` does.
        let (_stopping, _mutation) = match crate::operation::active(&operation_id) {
            Some(operation) => {
                let cancelled = || ComposeError::OperationCancelled {
                    operation_id: operation_id.clone(),
                };
                if operation.is_cancelled() {
                    return Err(cancelled());
                }
                crate::shutdown::ShutdownSignal::from_receiver(operation.cancellation())
                    .run(admitted)
                    .await
                    .ok_or_else(cancelled)?
            }
            None => admitted.await,
        };
        // Re-read only the retained graph: a mutation ahead of down may have replaced it.
        let current = only(self.teardown_scope(path, container).await?);
        let _current_stopping = gate.stop(current).await;
        crate::report::mutation_begin(path);
        let project = match self.loaded_project(path).await {
            Some(project) => project,
            None => self.project(path).await?,
        };
        Ok(match container {
            Some(key) if alone => project.down_alone(key, operation_id).await,
            _ => project.down(container, operation_id).await,
        })
    }

    /// The file a call meant: the one it named, else the project this daemon
    /// serves. A daemon started with `--up -f worker-compose.dev.yaml` holds
    /// that file, and a bare `compose::down` means it, not a
    /// `worker-compose.yaml` that happens to sit beside it. With no project
    /// loaded, a bare call means `worker-compose.yaml` in the daemon's own
    /// directory; with several, that file when it is one of them, and
    /// otherwise the call has to name one.
    pub(crate) async fn resolve_file(&self, file: Option<&Path>) -> Result<PathBuf> {
        static DEFAULT: &str = crate::cli::DEFAULT_COMPOSE_FILE;
        if let Some(file) = file {
            return Ok(file.to_path_buf());
        }
        let default = Path::new(DEFAULT);
        let mut loaded = self.project_files().await;
        match loaded.len() {
            0 if default.exists() => Ok(default.to_path_buf()),
            0 => Err(ComposeError::NoComposeFileHere { expected: DEFAULT }),
            1 => Ok(loaded.remove(0)),
            _ => {
                let default_key = default.canonicalize().ok();
                let is_default = |path: &PathBuf| {
                    default_key.is_some() && path.canonicalize().ok() == default_key
                };
                if loaded.iter().any(is_default) {
                    return Ok(default.to_path_buf());
                }
                loaded.sort();
                Err(ComposeError::ComposeFileAmbiguous {
                    loaded: loaded
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                })
            }
        }
    }

    /// Checks a declaration without taking it on.
    ///
    /// The file is read and answered for, and nothing is kept: this is the
    /// call a CI job makes, and it must not leave the daemon holding a project.
    pub async fn validate(&self, file: Option<&Path>) -> Result<crate::manifest::ValidationReport> {
        let file = self.resolve_file(file).await?;
        let file = file.as_path();
        if file.is_relative() && !file.exists() {
            return Err(ComposeError::RelativeFileMissing {
                path: file.to_path_buf(),
                cwd: std::env::current_dir().unwrap_or_default(),
            });
        }
        let mut compose = ComposeFile::load(file)?;
        self.engine_policy.validate_project(&compose)?;
        // Read-only: a lock that cannot be read leaves the packages' kinds unknown, nothing more.
        let _ = crate::lockfile::attach(&mut compose);
        let namespace = self.project_namespace(&compose);
        crate::manifest::validate_offline(&compose, &namespace)
    }

    pub async fn status(&self, file: Option<&Path>) -> Result<Arc<Project>> {
        let path = self.resolve_file(file).await?;
        let path = path.as_path();
        self.validate_engine_policy_file(path)?;
        self.project(path).await
    }

    /// `compose::status` of `file`: its project and a current snapshot of it
    /// ([`Self::current_status`]). A whole-project restart is one change for the snapshot: it
    /// waits for the restart's end. The two waits share one [`STATUS_BUSY_AFTER`], past which
    /// the answer is `PROJECT_BUSY`.
    pub(crate) async fn status_snapshot(
        &self,
        file: Option<&Path>,
    ) -> Result<(Arc<Project>, Vec<crate::project::ContainerStatus>)> {
        let deadline = tokio::time::Instant::now() + STATUS_BUSY_AFTER;
        let path = self.resolve_file(file).await?;
        let (_, entry) = self.mutation_lock(&path).await;
        let Ok(_restart) = tokio::time::timeout_at(deadline, entry.restart.read()).await else {
            return Err(ComposeError::ProjectBusy(Box::new(self.busy(&path).await)));
        };
        let project = self.status(Some(&path)).await?;
        let containers = self.current_status(&project, deadline).await?;
        Ok((project, containers))
    }

    /// The current state of every declared container of `project`, for `compose::status`.
    ///
    /// Waits [`STATUS_BUSY_AFTER`] at most for a current snapshot, never for persisted state:
    /// an `up`, a change or a supervised restart can hold the project for minutes (a build, an
    /// image pull). Past it, the answer is `PROJECT_BUSY`, which names what holds the project and
    /// where each worker of its operation is, so the caller sees what the project waits on.
    pub(crate) async fn current_status(
        &self,
        project: &Project,
        deadline: tokio::time::Instant,
    ) -> Result<Vec<crate::project::ContainerStatus>> {
        if let Ok(statuses) = tokio::time::timeout_at(deadline, project.status()).await {
            return statuses;
        }
        let busy = self.busy(project.file_path()).await;
        // What held the project may have let go while `busy` looked: then the snapshot is
        // there, and it is the answer.
        if let Some(statuses) = futures::FutureExt::now_or_never(project.status()) {
            return statuses;
        }
        Err(ComposeError::ProjectBusy(Box::new(busy)))
    }

    /// What holds `file`'s project, as far as this daemon knows: the change that holds its
    /// mutation lock, with each worker's latest phase when a client can follow its operation.
    async fn busy(&self, file: &Path) -> crate::error::BusyProject {
        let key = canonical_compose_file(file);
        // Looked up, not created: a project that no change or status call named has none yet.
        let entry = self.mutations.lock().await.get(&key).cloned();
        let holder = match &entry {
            Some(entry) => self.mutation_holder(entry).await,
            None => None,
        };
        let operation = match holder
            .as_ref()
            .and_then(|holder| holder.operation_id.as_deref())
        {
            Some(id) => self.operations.get(id).await,
            None => None,
        };
        let (elapsed_ms, containers) = match &operation {
            Some(operation) => (
                Some(u64::try_from(operation.elapsed().as_millis()).unwrap_or(u64::MAX)),
                operation
                    .latest_by_container()
                    .await
                    .into_iter()
                    .filter_map(|event| {
                        // Only a download's counts are bytes: a `waiting` event's `total` is its
                        // depth in the plan.
                        let bytes = event.phase == crate::operation::DOWNLOADING_PHASE;
                        Some(crate::error::BusyContainer {
                            container: event.container?,
                            elapsed_ms: event.elapsed_ms,
                            current: event.current.filter(|_| bytes),
                            total: event.total.filter(|_| bytes),
                            phase: event.phase,
                            detail: event.detail,
                        })
                    })
                    .collect(),
            ),
            None => (None, Vec::new()),
        };
        crate::error::BusyProject {
            file: key,
            function: holder.as_ref().map(|holder| holder.kind),
            operation_id: operation
                .as_ref()
                .map(|operation| operation.id().to_string()),
            elapsed_ms,
            containers,
        }
    }

    pub async fn logs(
        &self,
        file: Option<&Path>,
        container: Option<&str>,
        cursors: BTreeMap<String, LogCursor>,
        tail: usize,
        stream: Option<LogStream>,
        wait_ms: u64,
    ) -> Result<LogsOutcome> {
        let project = self.status(file).await?;
        project
            .logs(container, cursors, tail, stream, wait_ms)
            .await
    }

    /// Where every retained log of a project ends now, by container, declared or not.
    pub async fn log_ends(&self, file: Option<&Path>) -> Result<BTreeMap<String, LogCursor>> {
        self.status(file).await?.log_ends().await
    }

    fn validate_engine_policy_file(&self, path: &Path) -> Result<()> {
        if path.is_relative() && !path.exists() {
            return Err(ComposeError::RelativeFileMissing {
                path: path.to_path_buf(),
                cwd: std::env::current_dir().unwrap_or_default(),
            });
        }
        let text = std::fs::read_to_string(path).map_err(|source| ComposeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        self.validate_engine_policy_text(path, &text)
    }

    fn validate_engine_policy_text(&self, path: &Path, text: &str) -> Result<()> {
        let engine = crate::config::parse_engine_section(text, path)?;
        self.engine_policy
            .validate_engine_section(path, engine.as_ref())
    }

    /// Asks the daemon to shut down, and reports what it is about to stop.
    ///
    /// The teardown happens on the serve loop rather than here: the caller is
    /// waiting on this invocation, and a daemon that tore its engine connection
    /// down mid-reply would leave them holding a broken socket instead of an
    /// answer.
    pub async fn request_stop(&self) -> serde_json::Value {
        crate::engine_update::note_user_stop();
        self.shutdown.cancel();
        self.operations.cancel_all().await;
        self.stop_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let projects = self.projects.lock().await;
        serde_json::json!({
            "daemon": self.worker_name,
            "daemon_pid": std::process::id(),
            "stopping": projects.keys().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        })
    }

    /// Asks the serve loop to stop the daemon as `compose::stop` does, without cancelling the
    /// operations it answers for: an engine update restarts the process, and its operation
    /// continues there.
    pub(crate) async fn request_restart(&self) {
        self.shutdown.cancel();
        self.stop_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn stop_requested(&self) -> bool {
        self.stop_requested
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Drain supervision rather than aborting it: an in-flight lifecycle call
    /// owns processes and must finish reaping them before state is removed.
    async fn stop_supervisor(&self) {
        let mut supervisor = self.supervisor.lock().await;
        if let Some(task) = supervisor.as_mut() {
            let _ = task.await;
        }
        *supervisor = None;
    }

    /// Intentional shutdown: every project goes down, then the connection.
    pub async fn shutdown(&self) {
        // Publish before waiting for any project lock held by active work.
        self.shutdown.cancel();
        self.operations.cancel_all().await;
        self.stop_supervisor().await;
        // Not moved yet: a take-over that failed leaves the other daemon as it was. Before the
        // projects, whose shutdown ends the connection, and not at all without one.
        let own_handover = self.own_handover().take();
        if let Some((handover, _)) = own_handover
            && self.engine.is_connected()
        {
            self.engine.cancel_handover(&handover).await;
        }
        let projects: Vec<Arc<Project>> = self.loaded().await;
        for project in projects {
            project.shutdown().await;
        }
        self.engine.shutdown().await;
    }

    /// Leaves without touching what was not started here. Used when the engine
    /// refuses this daemon's registration.
    pub async fn abandon(&self) {
        self.shutdown.cancel();
        self.stop_supervisor().await;
        let projects: Vec<Arc<Project>> = self.loaded().await;
        for project in projects {
            project.abandon().await;
        }
        self.engine.shutdown().await;
    }

    /// Stops the workers of a daemon that was taken over and lost the engine, and does not
    /// connect again. The process stays until it is told to stop.
    async fn retire(&self) {
        crate::report::daemon_line(
            "lost the engine after being taken over: stopping the workers that were replaced; \
             the others stay, and are not restarted any more",
            false,
        );
        self.engine.mark_exited();
        self.engine.shutdown().await;
        for project in self.loaded().await {
            project.stop_taken().await;
        }
    }

    /// Notes each loss of the engine's connection, also one that ends before [`Self::supervise`]
    /// looks again: a tick of it lasts as long as what it does, a restart or a re-check included.
    async fn note_drops(
        weak: std::sync::Weak<Self>,
        shutdown: crate::shutdown::ShutdownSignal,
        drops: Arc<Drops>,
    ) {
        while shutdown
            .clone()
            .run(tokio::time::sleep(SUPERVISION_INTERVAL))
            .await
            .is_some()
        {
            let Some(daemon) = weak.upgrade() else { return };
            drops.note(daemon.engine.is_connected(), daemon.engine.is_taken_over());
        }
    }

    /// Starts the loop that notices a child dying after it was ready, and the
    /// connection coming back.
    ///
    /// One loop for every project rather than one per project: it holds each
    /// project's lock for microseconds at a time, and a daemon with ten
    /// projects should not cost ten timers.
    fn supervise(daemon: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak = Arc::downgrade(daemon);
        let shutdown = daemon.shutdown.signal();
        let drops = Arc::new(Drops::default());
        iii_compose_base::task::spawn(Self::note_drops(
            weak.clone(),
            shutdown.clone(),
            drops.clone(),
        ));
        iii_compose_base::task::spawn(async move {
            let mut ticks = 0u32;
            loop {
                if shutdown
                    .run(tokio::time::sleep(SUPERVISION_INTERVAL))
                    .await
                    .is_none()
                {
                    return;
                }
                let Some(daemon) = weak.upgrade() else { return };
                if daemon.shutdown.signal().requested() {
                    return;
                }

                // Noticed here too, before anything exits: once the later copy is gone,
                // nothing would show it any more.
                ticks = ticks.wrapping_add(1);
                if ticks.is_multiple_of(TAKEN_OVER_CHECK_EVERY)
                    && !daemon.loaded().await.is_empty()
                    && shutdown
                        .clone()
                        .run(daemon.engine.check_taken_over(DAEMON_WORKER_NAME))
                        .await
                        .is_none()
                {
                    return;
                }

                let connected = daemon.engine.is_connected();
                drops.note(connected, daemon.engine.is_taken_over());
                // Back on the engine, this daemon and its workers would take the names of the
                // copy that took it over whenever they asked first.
                if drops.once_taken_over() && !daemon.engine.has_exited() {
                    daemon.retire().await;
                }
                let reconnected = drops.ended(connected);

                if reconnected {
                    crate::identity::issue_again(&daemon.engine).await;
                }
                let projects: Vec<Arc<Project>> = daemon.loaded().await;
                for project in projects {
                    if reconnected {
                        project.reconcile_after_reconnect().await;
                    }
                    if shutdown.requested() {
                        return;
                    }
                    project.reap_unexpected_exits().await;
                    if shutdown.requested() {
                        return;
                    }
                    // After the reap, so a container that has just exited
                    // spends its first attempt on the tick that noticed rather
                    // than waiting for the next one.
                    project.drive_restarts().await;
                }
            }
        })
    }
}

/// The losses of the engine's connection that supervision has not dealt with yet.
#[derive(Default)]
struct Drops {
    any: std::sync::atomic::AtomicBool,
    taken_over: std::sync::atomic::AtomicBool,
}

impl Drops {
    fn note(&self, connected: bool, taken_over: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        if !connected {
            self.any.store(true, SeqCst);
            self.taken_over.fetch_or(taken_over, SeqCst);
        }
    }

    /// Whether one was after another copy took this daemon over, ended or not.
    fn once_taken_over(&self) -> bool {
        self.taken_over.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether one ended, said once.
    fn ended(&self, connected: bool) -> bool {
        connected && self.any.swap(false, std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
mod drops_tests {
    use super::Drops;

    /// A tick can last longer than an outage: what it did not see still counts.
    #[test]
    fn a_loss_that_ended_between_two_ticks_is_dealt_with() {
        let drops = Drops::default();
        drops.note(true, false);
        assert!(!drops.ended(true));
        drops.note(false, false);
        assert!(!drops.ended(false), "it has not ended");
        assert!(drops.ended(true));
        assert!(!drops.ended(true), "said once");
        // Before the take-over: the workers left here are still this copy's.
        drops.note(true, true);
        assert!(!drops.once_taken_over());
        drops.note(false, true);
        drops.note(true, true);
        assert!(drops.once_taken_over());
    }
}

/// The public result of a compose mutation.
///
/// Full per-container state remains available through status, logs, and daemon tracing.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct MutationOutcome {
    status: OpStatus,
    changed: bool,
    /// The primary worker named by a targeted mutation.
    #[serde(skip_serializing_if = "Option::is_none")]
    worker: Option<String>,
    /// Every explicitly requested worker when more than one was supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    workers: Option<Vec<String>>,
    /// Resolved package version when the mutation resolves one.
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    /// Other workers that the mutation had to change.
    #[serde(skip_serializing_if = "Option::is_none")]
    affected_workers: Option<Vec<String>>,
    /// Concise failure for the first worker that could not reach its target state.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<MutationError>,
    /// Workers that failed while the operation still succeeded, which is only
    /// possible for a container whose effective `required` value is `false`.
    ///
    /// `status: ok` used to mean every planned container is up. It now means
    /// every *required* one is, so the return has to name the rest rather than
    /// leave a caller to compare the plan against a later status call.
    #[serde(skip_serializing_if = "Option::is_none")]
    not_required_failures: Option<Vec<String>>,
}

impl MutationOutcome {
    /// Projects internal reconciliation results into the small mutation contract.
    pub(crate) fn from_operations<'a>(
        status: OpStatus,
        changed: bool,
        worker: Option<&str>,
        workers: Option<&[String]>,
        version: Option<String>,
        operations: impl Iterator<Item = &'a OpResult>,
    ) -> Self {
        let requested: std::collections::BTreeSet<&str> = workers
            .unwrap_or(&[])
            .iter()
            .map(String::as_str)
            .chain(worker)
            .collect();
        let mut affected_workers = std::collections::BTreeSet::new();
        let mut primary_error = None;
        // Reconciliation can restart and then start the same container. Keep
        // its first position, but let its last result describe the final state.
        let mut latest_container_errors = indexmap::IndexMap::new();

        for operation in operations {
            if primary_error.is_none() {
                primary_error = operation.primary_error.as_ref().map(MutationError::from);
            }
            for result in &operation.containers {
                if result.changed && !requested.contains(result.container.as_str()) {
                    affected_workers.insert(result.container.clone());
                }
                latest_container_errors.insert(
                    result.container.clone(),
                    result.error.as_ref().map(MutationError::from),
                );
            }
        }

        let first_container_error = latest_container_errors.values().find_map(Clone::clone);
        let failed: Vec<String> = latest_container_errors
            .iter()
            .filter_map(|(container, error)| error.as_ref().map(|_| container.clone()))
            .collect();
        let error = if status == OpStatus::Failed {
            primary_error.or(first_container_error)
        } else {
            None
        };
        // A succeeding operation with a failed container is the non-required
        // case and nothing else: a required failure is what makes the status
        // `failed` in the first place.
        let not_required_failures =
            (status == OpStatus::Ok && !failed.is_empty()).then_some(failed);

        Self {
            status,
            changed,
            worker: worker.map(str::to_owned),
            workers: workers
                .filter(|workers| workers.len() > 1)
                .map(|workers| workers.to_vec()),
            version,
            affected_workers: (!affected_workers.is_empty())
                .then(|| affected_workers.into_iter().collect()),
            error,
            not_required_failures,
        }
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.status == OpStatus::Failed
    }

    /// Whether the mutation changed the file or a running worker.
    pub(crate) fn changed(&self) -> bool {
        self.changed
    }

    /// The code and message of the first worker that could not reach its target state, when the
    /// mutation failed.
    pub(crate) fn error(&self) -> Option<(&str, &str)> {
        self.error
            .as_ref()
            .map(|error| (error.code.as_str(), error.message.as_str()))
    }

    /// Requested containers that ended in error while the operation still
    /// succeeded — only possible for a container whose effective `required`
    /// is false. A terminal progress event must name these: "every requested
    /// worker is ready" is false while one of them is not.
    pub(crate) fn not_required_failures(&self) -> &[String] {
        self.not_required_failures.as_deref().unwrap_or(&[])
    }
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema, PartialEq, Eq)]
struct MutationError {
    code: String,
    message: String,
}

impl From<&crate::lifecycle::OpError> for MutationError {
    fn from(error: &crate::lifecycle::OpError) -> Self {
        Self {
            code: error.code.clone(),
            message: error
                .message
                .split(". It last said:\n")
                .next()
                .unwrap_or(&error.message)
                .to_string(),
        }
    }
}

/// What every compose daemon registers as.
///
/// Fixed, and the exclusion depends on it: `(default, compose)` is a lease the
/// engine hands to one connection, so a second daemon is refused at
/// registration rather than left running unreachable.
pub const DAEMON_WORKER_NAME: &str = "compose";

/// Supervision ticks between two looks at whether another daemon took this one over.
const TAKEN_OVER_CHECK_EVERY: u32 = 4;
/// How long moving the daemon's own name may take.
const OWN_HANDOVER_WAIT: Duration = Duration::from_secs(30);
/// How long before trying again to move it.
const OWN_HANDOVER_RETRY: Duration = Duration::from_secs(5);

/// Opens the handover of the daemon name `compose` in `namespace`, for a daemon about to connect
/// with `--take-over`. `None` when nobody holds the name, when its holder runs other projects and
/// no copy of `file`'s, or after waiting up to `wait` for the holder to leave an engine that
/// cannot hand it over.
pub(crate) async fn open_own_handover(
    engine_url: &str,
    namespace: &str,
    project_namespace: &str,
    file: &ComposeFile,
    wait: Duration,
    token: &str,
) -> Option<String> {
    // Under a name of its own: the daemon's is what is being handed over.
    let name = format!("compose-take-over:{}", uuid::Uuid::new_v4().simple());
    let engine = EngineClient::connect(engine_url, &name, namespace);
    if engine
        .is_registered(namespace, DAEMON_WORKER_NAME)
        .await
        .unwrap_or(false)
        && engine
            .runs_only_other_projects(project_namespace, file)
            .await
    {
        // The engine refuses this daemon the name, as it does to any `--up`.
        crate::report::daemon_line(
            "the compose daemon that is running has no copy of this project to take over",
            true,
        );
        engine.shutdown().await;
        return None;
    }
    let handover = match engine
        .open_handover_as(namespace, DAEMON_WORKER_NAME, token, false)
        .await
    {
        Ok(handover) => Some(handover),
        Err(error) if crate::engine::nobody_holds_it(&error) => None,
        // The engine refuses this daemon the name, now as after a wait.
        Err(error) if crate::engine::of_another_principal(&error) => {
            let refused = format!("cannot take over the compose daemon that is running: {error}");
            crate::report::daemon_line(&refused, true);
            None
        }
        Err(error) => {
            crate::report::daemon_line(
                &format!("waiting for the compose daemon that is running to stop: {error}"),
                false,
            );
            let held = async {
                while engine
                    .is_registered(namespace, DAEMON_WORKER_NAME)
                    .await
                    .unwrap_or(false)
                {
                    tokio::time::sleep(SUPERVISION_INTERVAL).await;
                }
            };
            // Still held, the engine refuses this daemon, which says why.
            let _ = tokio::time::timeout(wait, held).await;
            None
        }
    };
    engine.shutdown().await;
    handover
}

/// Writes through a temporary file in the same directory, then renames.
///
/// A compose file half-written is a project that will not start and an operator
/// with no copy of what it said before. The rename is atomic within a
/// filesystem, so a reader sees the old file or the new one.
fn write_atomically(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;

    // A symlinked compose file keeps its link: the rename replaces the target.
    let path = &std::fs::canonicalize(path).map_err(|source| ComposeError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let permissions = std::fs::metadata(path)
        .map_err(|source| ComposeError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .permissions();
    let temp = path.with_extension(format!("compose-edit-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = open_private_temp(&temp).map_err(|source| ComposeError::Io {
        path: temp.clone(),
        source,
    })?;
    if let Err(source) = file.set_permissions(permissions) {
        drop(file);
        let _ = std::fs::remove_file(&temp);
        return Err(ComposeError::Io { path: temp, source });
    }
    if let Err(source) = file.write_all(text.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(&temp);
        return Err(ComposeError::Io { path: temp, source });
    }
    if let Err(source) = file.sync_all() {
        drop(file);
        let _ = std::fs::remove_file(&temp);
        return Err(ComposeError::Io { path: temp, source });
    }
    drop(file);
    std::fs::rename(&temp, path).map_err(|source| {
        let _ = std::fs::remove_file(&temp);
        ComposeError::Io {
            path: path.to_path_buf(),
            source,
        }
    })
}

/// The preparation of a `compose::up`, as a `dyn` future: see [`Daemon::up_until_shutdown`].
type PreparingUp<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<PreparedProject>> + Send + 'a>>;

/// The project, the file as declared on disk, resolved, and its lock.
type PreparedProject = (Arc<Project>, ComposeFile, crate::lockfile::PreparedLock);

/// What [`Daemon::plan_start`] made ready.
struct StartPlan {
    /// The compose file and its lock, as read.
    read: (String, Option<Vec<u8>>),
    edited: String,
    compose: ComposeFile,
    prepared: crate::lockfile::PreparedLock,
    /// Declarations the held project takes whole: what the explicit VM mode rewrote.
    rewritten: Vec<String>,
    updated_adapter: Option<String>,
}

impl StartPlan {
    fn read(file: &Path) -> Result<(String, Option<Vec<u8>>)> {
        let text = std::fs::read_to_string(file).map_err(|source| ComposeError::Io {
            path: file.to_path_buf(),
            source,
        })?;
        let lock = crate::lockfile::lock_path(&canonical_compose_file(file));
        Ok((text, std::fs::read(lock).ok()))
    }
}

/// What a call takes from the file on disk for the workers that the project holds already. The rest
/// keeps its declaration and its files in `.iii/workers/`: see [`Project::left_alone`].
#[derive(Clone, Copy)]
enum Takes<'a> {
    /// Nothing: `compose::restart` and `compose::build` work from what the project holds.
    Nothing,
    /// What does not run, for a `compose::add` that starts it.
    Stopped,
    /// The edit that a `compose::up` of this container, or of all, applies.
    Edit(Option<&'a str>),
}

/// The `requested` workers of `file`, dependents first. A VM container starts after its adapter
/// (`start_after`, spec 7.1), so it goes before the adapter it boots through: removing the VM
/// still finds the adapter running, never restarting one this removal took.
pub(crate) fn removal_order(
    file: &crate::ComposeFile,
    requested: &BTreeSet<&str>,
) -> Result<Vec<String>> {
    // A 0.26 VM need not list its adapter in `start_after`: ordered as if it did, the VM stops
    // before the adapter, so its cleanup does not find the adapter stopped and start it again,
    // and the adapter still stops before what it starts after. An edge that would close a cycle
    // is left out.
    let mut ordered = file.clone();
    if let Some(adapter) = crate::sandbox::adapter_key(file, crate::sandbox::adapter_name(file))? {
        let vms: Vec<String> = file
            .containers
            .iter()
            .filter(|(key, container)| {
                **key != adapter
                    && !container.start_after.contains(&adapter)
                    && (crate::sandbox::runs_in_vm(container)
                        || crate::sandbox::migration_due(file, container))
            })
            .map(|(key, _)| key.clone())
            .collect();
        for vm in vms {
            let edges = &mut ordered
                .containers
                .get_mut(&vm)
                .expect("declared")
                .start_after;
            edges.push(adapter.clone());
            if ordered.start_order().is_err() {
                ordered
                    .containers
                    .get_mut(&vm)
                    .expect("declared")
                    .start_after
                    .pop();
            }
        }
    }
    let order = ordered.start_order()?;
    Ok(order
        .into_iter()
        .rev()
        .filter(|worker| requested.contains(worker.as_str()))
        .collect())
}

/// [`removal_order`] of `requested` and the adapter `adapter`, which goes with them.
fn removal_order_with(
    file: &crate::ComposeFile,
    requested: &BTreeSet<&str>,
    adapter: &str,
) -> Result<Vec<String>> {
    let mut all = requested.clone();
    all.insert(adapter);
    removal_order(file, &all)
}

/// How a failed rebuild of an add or update is finished: retrying it, which rebuilds the
/// container and restarts it on the version the file and the lock name.
fn rebuild_retry(operation: &str, cascaded: bool) -> String {
    let finish = format!(
        "fix its build, then retry the {operation}, which rebuilds it and restarts it on that \
         version."
    );
    if cascaded {
        format!(
            "The file and the lock already name its new version. It could not stay on its previous \
             build: its adapter restarts in this {operation}, and its VM ends with it, so it starts \
             again and builds then, and stays down if that build fails. To finish it, fix its \
             build, then retry the {operation}, which rebuilds it and starts it on that version."
        )
    } else {
        format!(
            "The file and the lock already name its new version, and it keeps running on its \
             previous build. To finish it, {finish}"
        )
    }
}

/// An update resolved and installed into the package cache, not yet written: see
/// [`Daemon::stage_update`].
pub(crate) struct StagedUpdate {
    path: PathBuf,
    text: String,
    edited: String,
    prepared: crate::lockfile::PreparedLock,
    /// Each worker that moves, from the version it had (if known) to the one it gets.
    pub(crate) changed_versions: BTreeMap<String, (Option<String>, String)>,
}

impl StagedUpdate {
    /// Writes the file and the lock it prepared. The project picks them up when it next starts.
    pub(crate) fn persist(&self) -> Result<()> {
        persist_mutation(&self.path, &self.text, &self.edited, &self.prepared)
    }
}

/// Persists one compose mutation while keeping its YAML and lock consistent.
///
/// The lock writer is atomic by itself. If it fails after the compose file was
/// replaced, restore the previous compose text while the mutation lock is held.
pub(crate) fn persist_mutation(
    path: &Path,
    previous: &str,
    edited: &str,
    prepared: &crate::lockfile::PreparedLock,
) -> Result<()> {
    let compose_changed = previous != edited;
    if compose_changed {
        write_atomically(path, edited)?;
    }
    if let Err(lock_error) = prepared.write_if_changed() {
        if compose_changed && let Err(rollback_error) = write_atomically(path, previous) {
            return Err(ComposeError::MutationRollbackFailed {
                path: path.to_path_buf(),
                lock_error: lock_error.to_string(),
                rollback_error: rollback_error.to_string(),
            });
        }
        return Err(lock_error);
    }
    Ok(())
}

/// Creates an empty, collision-safe staging file, with mode 0600 on Unix.
fn open_private_temp(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Drop graph-expanded dependencies the compose file already declares.
///
/// `compose::add worker=X` resolves X's whole dependency graph. Only nodes not
/// yet declared are added, plus what the caller explicitly asked for: a pin the
/// operator wrote stays theirs, and `compose::update worker=<dep>@<version>` is
/// how a version moves. A declared dependency whose pin differs from what the
/// registry resolved is logged, never rewritten or forced into the lock.
fn keep_declared_dependencies(
    wanted: Vec<crate::edit::NewContainer>,
    asked: &BTreeSet<String>,
    declared: &ComposeFile,
    selected_versions: &mut BTreeMap<String, String>,
) -> Vec<crate::edit::NewContainer> {
    let wanted = wanted
        .into_iter()
        .filter(|worker| {
            if asked.contains(&worker.key) {
                return true;
            }
            let Some(existing) = declared.containers.get(&worker.key) else {
                return true;
            };
            if let crate::edit::Source::Package {
                version: Some(resolved),
                ..
            } = &worker.source
                && existing.version.as_deref() != Some(resolved.as_str())
            {
                crate::report::daemon_line(
                    &format!(
                        "{}: kept the declared version {} (the registry resolved {resolved} for this \
                         add); run compose::update worker={}@{resolved} to move it",
                        worker.key,
                        existing.version.as_deref().unwrap_or("unpinned"),
                        worker.key
                    ),
                    true,
                );
            }
            false
        })
        .collect::<Vec<_>>();
    let wanted_keys = wanted
        .iter()
        .map(|worker| worker.key.as_str())
        .collect::<BTreeSet<_>>();
    selected_versions.retain(|key, _| wanted_keys.contains(key.as_str()));
    wanted
}

/// Turns one registry answer into graph candidates using the effective `reference`. The
/// dependency planner keeps package identities separately and restores explicit roots' raw
/// references only after release comparisons and retargeting, before persistence.
///
/// Engine-kind dependencies are omitted because the engine already provides
/// them. Existing local dependencies are kept as opaque boundaries because
/// their source and dependency tree belong to the operator. An engine-kind
/// root is different: silently omitting the exact worker the caller requested
/// would make `compose::add` report success without changing the project, so
/// reject it with migration guidance instead.
pub(crate) fn expand_graph(
    asked: &crate::edit::NewContainer,
    reference: &str,
    graph: crate::registry::Graph,
    path_workers: &BTreeSet<String>,
) -> Result<Vec<crate::edit::NewContainer>> {
    if let Some(root) = graph.nodes.iter().find(|node| node.name == asked.key)
        && root.kind == "engine"
    {
        let guidance = if crate::config::CONFIGURABLE_ENGINE_WORKERS.contains(&root.name.as_str()) {
            format!("Configure it under engine.workers.{} instead.", root.name)
        } else {
            "It is injected automatically and must not be declared.".to_string()
        };
        return Err(ComposeError::EngineWorkerIsBuiltin {
            container: asked.key.clone(),
            name: root.name.clone(),
            guidance,
        });
    }

    // What the reference puts before its worker name, shared by the graph's
    // other workers. A scoped name keeps its own slash: `registry.example/@acme/ade`
    // has the host `registry.example`, and `@acme/ade` none.
    let host = crate::registry::reference_prefix(reference);

    let nodes: BTreeMap<&str, &crate::registry::Node> = graph
        .nodes
        .iter()
        .map(|node| (node.name.as_str(), node))
        .collect();

    // A local declaration is an operator-owned implementation of that worker.
    // Keep it as the dependency boundary instead of replacing it with the
    // registry package or inheriting the published package's dependency tree.
    // `path_workers` holds container keys while the graph holds package names:
    // a local container stands in for the dependency that would be declared
    // under its key, so `queue` for `@acme/queue` as for `queue`.
    let mut reachable = BTreeSet::new();
    let mut satisfied_by_path = BTreeSet::new();
    let mut visit = vec![asked.key.clone()];
    while let Some(name) = visit.pop() {
        if name != asked.key && path_workers.contains(crate::registry::container_key(&name)) {
            satisfied_by_path.insert(name);
            continue;
        }
        if nodes
            .get(name.as_str())
            .is_some_and(|node| node.kind == "engine")
        {
            continue;
        }
        if !reachable.insert(name.clone()) {
            continue;
        }
        visit.extend(
            graph
                .edges
                .iter()
                .filter(|(from, to)| from == &name && to != &name)
                .map(|(_, to)| to.clone()),
        );
    }

    let mut declarable = if satisfied_by_path.is_empty() {
        graph
            .nodes
            .iter()
            .filter(|node| node.kind != "engine")
            .map(|node| node.name.clone())
            .collect()
    } else {
        reachable
    };
    declarable.insert(asked.key.clone());

    // A registry dependency is named by its package name, retargeted to its container
    // key later; a local one by the key of the container that stands in for it.
    let needs = |name: &str| -> Vec<String> {
        let mut needed: Vec<String> = graph
            .edges
            .iter()
            .filter(|(from, to)| {
                from == name
                    && to != name
                    && (declarable.contains(to) || satisfied_by_path.contains(to))
            })
            .map(|(_, to)| {
                if declarable.contains(to) {
                    to.clone()
                } else {
                    crate::registry::container_key(to).to_string()
                }
            })
            .collect();
        needed.sort();
        needed.dedup();
        needed
    };

    let container = |node: &crate::registry::Node| crate::edit::NewContainer {
        key: node.name.clone(),
        source: crate::edit::Source::Package {
            reference: if host.is_empty() {
                node.name.clone()
            } else {
                format!("{host}/{}", node.name)
            },
            version: Some(node.version.clone()),
        },
        start_after: needs(&node.name),
        fields: serde_yaml::Mapping::new(),
    };

    // Registry nodes are a set, not an ordered plan. Derive a deterministic
    // dependency-first order from the edges, preferring the requested root
    // only after other ready nodes so independent registry entries cannot put
    // it before a dependency that becomes ready in the same wave.
    // The order follows the package edges between declarable nodes only: a local key in
    // `needs` may spell a package name (`queue` standing in for `@acme/queue` while the
    // package `queue` is requested), and is no edge between registry nodes.
    let mut pending: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for name in &declarable {
        let dependencies: BTreeSet<&String> = graph
            .edges
            .iter()
            .filter(|(from, to)| from == name && to != name && declarable.contains(to))
            .map(|(_, to)| to)
            .collect();
        pending.insert(name.clone(), dependencies.len());
        for dependency in dependencies {
            dependents
                .entry(dependency.clone())
                .or_default()
                .push(name.clone());
        }
    }
    for entries in dependents.values_mut() {
        entries.sort();
        entries.dedup();
    }

    let mut ready: std::collections::BTreeSet<String> = pending
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(name, _)| name.clone())
        .collect();
    let mut order = Vec::with_capacity(declarable.len());
    while !ready.is_empty() {
        let next = ready
            .iter()
            .find(|name| name.as_str() != asked.key)
            .or_else(|| ready.iter().next())
            .cloned()
            .expect("ready is known to be non-empty");
        ready.remove(&next);
        order.push(next.clone());

        for dependent in dependents.get(&next).cloned().unwrap_or_default() {
            if let Some(count) = pending.get_mut(&dependent) {
                *count -= 1;
                if *count == 0 {
                    ready.insert(dependent);
                }
            }
        }
    }
    if order.len() != declarable.len() {
        // Whatever is left waits on itself: name the cycle among it, each
        // edge after the release that declares it.
        let ordered: BTreeSet<&String> = order.iter().collect();
        let left: Vec<(&String, Vec<String>)> = declarable
            .iter()
            .filter(|name| !ordered.contains(name))
            .map(|name| {
                let requires = graph
                    .edges
                    .iter()
                    .filter(|(from, to)| from == name && to != name && declarable.contains(to))
                    .map(|(_, to)| to.clone())
                    .collect();
                (name, requires)
            })
            .collect();
        let graph = left
            .iter()
            .map(|(name, requires)| (name.as_str(), requires.as_slice()));
        let Some(cycle) = crate::dag::find_cycle(graph) else {
            return Err(ComposeError::DependencyCycle {
                path: "unresolved registry dependencies".to_string(),
                cycle: Vec::new(),
                edges: Vec::new(),
            });
        };
        let (registry, _) = crate::registry::split_reference(reference);
        let edges = crate::dag::cycle_edges(&cycle, |from, _| {
            nodes
                .get(from)
                .map(|node| crate::dag::EdgeOrigin::Registry {
                    package: crate::dependencies::release_label(&registry, from, &node.version),
                })
        })
        .unwrap_or_default();
        return Err(ComposeError::DependencyCycle {
            path: cycle.join(" -> "),
            cycle,
            edges,
        });
    }

    order
        .into_iter()
        .map(|name| {
            if name == asked.key {
                let mut root = asked.clone();
                root.start_after = needs(&asked.key);
                if let Some(node) = nodes.get(asked.key.as_str()) {
                    let version = match &root.source {
                        crate::edit::Source::Package {
                            version: Some(version),
                            ..
                        } => version.clone(),
                        _ => node.version.clone(),
                    };
                    root.source = crate::edit::Source::Package {
                        reference: reference.to_string(),
                        version: Some(version),
                    };
                }
                Ok(root)
            } else {
                nodes.get(name.as_str()).map(|node| container(node)).ok_or(
                    ComposeError::UnknownDependency {
                        container: asked.key.clone(),
                        dependency: name,
                    },
                )
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn whole_project_restart_finishes_replacement_after_operation_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  worker:\n    worker: path://.\n    scripts: { run: echo ready }\n",
        )
        .unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("restart-cancel-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let original = daemon.project(&path).await.unwrap();
        let operation = daemon.operations.create(1).await;
        // Call the committed restart phase directly: admission already passed,
        // and cancellation must not stop the up half once down begins.
        operation.cancel();
        let plan = daemon.plan_start(&path, false, Takes::Nothing).await;
        let mut restart = Box::pin(daemon.restart_project(&path, plan.unwrap(), operation.id()));
        let polled = futures::poll!(restart.as_mut());
        assert!(
            polled.is_pending(),
            "restart must reach replacement startup: {polled:?}"
        );
        let loaded = daemon.loaded().await;
        assert_eq!(loaded.len(), 1);
        assert!(
            !Arc::ptr_eq(&loaded[0], &original),
            "replacement project was not loaded"
        );
        assert!(crate::lockfile::lock_path(&path).exists());

        // Unlike operation cancellation, process shutdown must still interrupt
        // the replacement while it waits for the disconnected engine.
        daemon.request_stop().await;
        let (_down, up) = tokio::time::timeout(Duration::from_secs(1), restart)
            .await
            .expect("daemon shutdown must interrupt replacement")
            .unwrap();
        assert_eq!(up.primary_error.unwrap().code, "OPERATION_CANCELLED");
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn a_call_without_a_file_means_the_project_this_daemon_serves() {
        let dir = tempfile::tempdir().unwrap();
        let text =
            "containers:\n  worker:\n    worker: path://.\n    scripts: { run: echo ready }\n";
        let dev = dir.path().join("worker-compose.dev.yaml");
        std::fs::write(&dev, text).unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("default-file-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        daemon.project(&dev).await.unwrap();

        // The only project is the one a bare call means, whatever its name.
        let resolved = daemon.resolve_file(None).await.unwrap();
        assert_eq!(
            resolved.canonicalize().unwrap(),
            dev.canonicalize().unwrap()
        );
        // A named file still wins.
        let named = dir.path().join("named.yaml");
        assert_eq!(daemon.resolve_file(Some(&named)).await.unwrap(), named);

        // With two projects, neither of them this directory's
        // worker-compose.yaml, a bare call is refused instead of guessed.
        // Its own directory: two files in one directory share a state dir.
        let other_dir = dir.path().join("other");
        std::fs::create_dir(&other_dir).unwrap();
        let other = other_dir.join("other.yaml");
        std::fs::write(&other, text).unwrap();
        daemon.project(&other).await.unwrap();
        let err = daemon.resolve_file(None).await.unwrap_err();
        assert_eq!(err.code(), "COMPOSE_FILE_AMBIGUOUS");
        assert!(err.to_string().contains("worker-compose.dev.yaml"), "{err}");
        assert!(err.to_string().contains("other.yaml"), "{err}");
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_drains_supervision_before_clearing_project_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  worker:\n    worker: path://.\n    scripts: { run: echo ready }\n",
        )
        .unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("supervisor-drain-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        daemon.project(&path).await.unwrap();
        // Replace only the idle test supervisor with a deterministic in-flight
        // writer. Production shutdown must join it, not abort it or race it.
        let original = daemon.supervisor.lock().await.take().unwrap();
        original.abort();
        let _ = original.await;
        let store = crate::state::StateStore::for_project(&daemon.daemon_namespace, &path).unwrap();
        let writer_store = store.clone();
        let snapshot = crate::state::DaemonState::new(&path, "default");
        let mut shutdown = daemon.shutdown.signal();
        let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let did_complete = Arc::clone(&completed);
        *daemon.supervisor.lock().await = Some(tokio::spawn(async move {
            shutdown.wait().await;
            tokio::task::yield_now().await;
            writer_store.save(&snapshot).unwrap();
            did_complete.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        tokio::time::timeout(Duration::from_secs(1), daemon.shutdown())
            .await
            .unwrap();
        assert!(completed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(daemon.supervisor.lock().await.is_none());
        assert!(
            !store.path().exists(),
            "supervision recreated state after cleanup"
        );
    }

    #[tokio::test]
    async fn daemon_shutdown_cancels_registered_operations_before_project_cleanup() {
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("cancel-operations-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let operation = daemon.operations.create(1).await;
        daemon.shutdown().await;
        assert!(operation.is_cancelled());
        assert!(*operation.cancellation().borrow());
        assert!(daemon.shutdown.signal().requested());
    }

    #[tokio::test]
    async fn daemon_shutdown_unblocks_remote_up() {
        assert_shutdown_unblocks_project(false).await;
    }

    #[tokio::test]
    async fn daemon_shutdown_unblocks_restart() {
        assert_shutdown_unblocks_project(true).await;
    }

    async fn assert_shutdown_unblocks_project(restart: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  worker:\n    worker: path://.\n    scripts: { run: echo ready }\n",
        )
        .unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("cancel-project-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let project = daemon.project(&path).await.unwrap();
        let mut work: std::pin::Pin<Box<dyn std::future::Future<Output = OpResult>>> = if restart {
            Box::pin(project.restart_one("worker", "cancel-restart".into()))
        } else {
            Box::pin(project.up(None, "cancel-up".into()))
        };
        assert!(futures::poll!(work.as_mut()).is_pending());
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(work, daemon.shutdown())
        })
        .await
        .expect("shutdown must cancel the operation holding the project lock");
        assert_eq!(result.status, OpStatus::Failed);
        assert_eq!(result.primary_error.unwrap().code, "OPERATION_CANCELLED");
    }

    #[tokio::test]
    async fn the_refusals_name_the_operation_that_holds_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(&path, "workers: []\n").unwrap();
        let key = path.canonicalize().unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("refusal-holder-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let holder = |error: ComposeError| match error {
            ComposeError::MutationInProgress { path, holder } => {
                assert_eq!(path, key);
                holder
            }
            other => panic!("{other}"),
        };

        // A followable operation is named with its kind.
        daemon
            .operations
            .create_with_id("compose:demo-update".to_string(), 1)
            .await
            .unwrap();
        let held = daemon
            .lock_mutation(&path, "compose::update", "compose:demo-update")
            .await;
        let refused = daemon.try_lock_every_mutation(&path).await.unwrap_err();
        assert_eq!(refused.code(), "MUTATION_IN_PROGRESS");
        assert!(
            refused
                .to_string()
                .starts_with("compose::update is running on "),
            "{refused}"
        );
        assert_eq!(
            holder(refused),
            Some(crate::error::MutationHolder {
                kind: "compose::update",
                operation_id: Some("compose:demo-update".to_string()),
            })
        );
        drop(held);

        // One no client can follow (an `up`, `down` or `restart` called without a stream) is
        // named by its kind only.
        let held = daemon
            .lock_mutation(&path, "compose::restart", "4f0e-not-an-operation")
            .await;
        assert_eq!(
            holder(daemon.try_lock_every_mutation(&path).await.unwrap_err()),
            Some(crate::error::MutationHolder {
                kind: "compose::restart",
                operation_id: None,
            })
        );
        drop(held);

        // Released, the lock forgets its holder and an engine update takes it.
        let every = daemon.try_lock_every_mutation(&path).await.unwrap();
        assert_eq!(every.len(), 1);
        drop(every);

        // The engine update's refusal names its operation once it has one, and forgets it
        // when it ends.
        assert!(daemon.set_engine_update_running(true));
        let running = |daemon: &Daemon| match daemon.refuse_during_engine_update().unwrap_err() {
            ComposeError::EngineUpdateRunning { operation_id } => operation_id,
            other => panic!("{other}"),
        };
        assert_eq!(running(&daemon), None);
        // So is a check of what an update would move: the file and its lock are about to change.
        let check = daemon.update_check(Some(&path), &[]).await.unwrap_err();
        assert_eq!(check.code(), "ENGINE_UPDATE_RUNNING", "{check}");
        daemon.name_engine_update("compose:demo-engine-update");
        assert_eq!(
            running(&daemon).as_deref(),
            Some("compose:demo-engine-update")
        );
        assert_eq!(
            daemon.engine_update_running().to_string(),
            "an engine update is running (operation compose:demo-engine-update); try again \
             once it finished"
        );
        assert!(daemon.set_engine_update_running(false));
        daemon.refuse_during_engine_update().unwrap();
        assert!(daemon.set_engine_update_running(true));
        assert_eq!(running(&daemon), None);
        daemon.set_engine_update_running(false);
    }

    #[tokio::test]
    async fn update_check_refuses_an_overlapping_engine_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  worker:\n    worker: path://.\n    scripts: { run: echo ready }\n",
        )
        .unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("check-overlap-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        daemon.project(&path).await.unwrap();
        for finished in [false, true] {
            // Hold file selection after admission, without racing a timer.
            let projects = daemon.projects.lock().await;
            let mut check = Box::pin(daemon.update_check(None, &[]));
            assert!(futures::poll!(check.as_mut()).is_pending());
            assert!(daemon.set_engine_update_running(true));
            daemon.name_engine_update("engine-1");
            if finished {
                assert!(daemon.set_engine_update_running(false));
            }
            drop(projects);
            let error = check.await.unwrap_err();
            assert_eq!(error.code(), "ENGINE_UPDATE_RUNNING");
            if !finished {
                assert!(error.to_string().contains("engine-1"));
                assert!(daemon.set_engine_update_running(false));
            }
            daemon.update_check(None, &[]).await.unwrap();
        }
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn remote_stop_cancels_pending_and_future_preparation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("cancel-admission-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let _lock = daemon.lock_mutation(&path, "compose::add", "test").await;
        let mut up = Box::pin(daemon.up(Some(&path), None, "queued".into()));
        assert!(futures::poll!(up.as_mut()).is_pending());
        daemon.request_stop().await;
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), up)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code(), "OPERATION_CANCELLED");
        let error = daemon
            .up_frozen(Some(&path), None, "later".into())
            .await
            .unwrap_err();
        assert_eq!(error.code(), "OPERATION_CANCELLED");
        daemon.shutdown().await;
    }

    /// A first `--up` held the project for minutes (a stalled image pull), and every
    /// `compose::status` timed out without saying what the start waited on.
    #[tokio::test]
    async fn status_answers_project_busy_naming_what_holds_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  state:\n    worker: path://.\n    scripts: { run: echo ready }\n  \
             fxbare:\n    worker: path://.\n    scripts: { run: echo ready }\n",
        )
        .unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("busy-status-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let project = daemon.status(Some(&path)).await.unwrap();
        assert_eq!(
            daemon
                .current_status(&project, tokio::time::Instant::now() + STATUS_BUSY_AFTER)
                .await
                .unwrap()
                .len(),
            2
        );

        // The first `--up` holds the project through a long build, under its operation.
        let operation = daemon.operations.create(1).await;
        // A `waiting` event's `total` is its depth in the plan, never bytes.
        operation
            .emit_tree("api", 2, "waiting for dependencies")
            .await;
        operation.emit_download("cache", 10, Some(40)).await;
        operation
            .emit(Some("fxbare"), "ready", "registered with engine")
            .await;
        operation
            .emit(
                Some("state"),
                "building",
                "no build yet; running scripts.build",
            )
            .await;
        let mutation = daemon
            .lock_mutation(&path, "compose::up", operation.id())
            .await;
        let held = project.hold_as_lifecycle().await;

        let busy = || async {
            let began = std::time::Instant::now();
            let error = tokio::time::timeout(
                STATUS_BUSY_AFTER + Duration::from_secs(3),
                daemon.current_status(&project, tokio::time::Instant::now() + STATUS_BUSY_AFTER),
            )
            .await
            .expect("a held project answers within the bound")
            .unwrap_err();
            // It waited for a current snapshot first: no rows older than one.
            assert!(began.elapsed() >= STATUS_BUSY_AFTER, "{error}");
            assert_eq!(error.code(), "PROJECT_BUSY", "{error}");
            (
                error.to_string(),
                serde_json::Value::Object(error.details().expect("PROJECT_BUSY has details")),
            )
        };

        let (message, details) = busy().await;
        let file = path.canonicalize().unwrap();
        assert_eq!(details["file"], file.display().to_string());
        assert_eq!(details["function"], "compose::up");
        assert_eq!(details["operation_id"], operation.id());
        assert!(details["elapsed_ms"].is_u64(), "{details}");
        let phases = details["containers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                assert!(row["elapsed_ms"].is_u64(), "{row}");
                (
                    row["container"].as_str().unwrap(),
                    row["phase"].as_str().unwrap(),
                    row["detail"].as_str().unwrap(),
                    row.get("current").cloned(),
                    row.get("total").cloned(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            phases,
            [
                ("api", "waiting", "waiting for dependencies", None, None),
                (
                    "cache",
                    "downloading",
                    "Downloading cache",
                    Some(serde_json::json!(10)),
                    Some(serde_json::json!(40))
                ),
                ("fxbare", "ready", "registered with engine", None, None),
                (
                    "state",
                    "building",
                    "no build yet; running scripts.build",
                    None,
                    None
                ),
            ]
        );
        assert_eq!(
            message,
            format!(
                "compose::up is running on {} (operation {}): api waiting, cache downloading, \
                 fxbare ready, state building; call compose::status again, or follow the \
                 operation with compose::operation",
                file.display(),
                operation.id()
            )
        );

        // A supervised restart holds the project with no change running: nothing to name.
        drop(mutation);
        let (message, details) = busy().await;
        assert_eq!(
            details,
            serde_json::json!({ "file": file.display().to_string(), "containers": [] })
        );
        assert_eq!(
            message,
            format!(
                "a task of this daemon holds {}, such as a restart after a worker exited; call \
                 compose::status again",
                file.display()
            )
        );

        // Let go, the current snapshot answers again.
        drop(held);
        assert_eq!(
            daemon
                .current_status(&project, tokio::time::Instant::now() + STATUS_BUSY_AFTER)
                .await
                .unwrap()
                .len(),
            2
        );
        daemon.shutdown().await;
    }

    /// A whole-project `compose::restart` whose start fails shows `failed` to every
    /// `compose::status` reader, never the `stopped` between its stop and its start.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_restart_whose_start_fails_shows_no_stopped_between() {
        use crate::state::ChildStatus;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("api")).unwrap();
        let path = root.join("worker-compose.yaml");
        let file = |run: &str| {
            format!(
                "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  \
                 api: {{worker: path://./api, scripts: {{run: '{run}'}}}}\n"
            )
        };
        // `$$` is the file's escape of `$`: the shell gets `$$`.
        let runs = format!("echo $$$$ > {}/api/pid; exec sleep 60", root.display());
        std::fs::write(&path, file(&runs)).unwrap();
        let daemon = connected_daemon("restart-fails", pid_engine(&root).await).await;
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = cache_dir.path().to_path_buf();
        let up = crate::state::TEST_PACKAGE_CACHE
            .scope(cache.clone(), daemon.up(Some(&path), None, "up".into()))
            .await
            .unwrap();
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        // The restart reads the file again: its start fails. It removes the pid of the stopped
        // run first, which a new process could reuse.
        std::fs::write(
            &path,
            file(&format!("rm -f {}/api/pid; exit 3", root.display())),
        )
        .unwrap();

        let done = Arc::new(AtomicBool::new(false));
        let reader = tokio::spawn(crate::state::TEST_PACKAGE_CACHE.scope(cache.clone(), {
            let (daemon, path, done) = (daemon.clone(), path.clone(), done.clone());
            async move {
                let mut seen: Vec<(ChildStatus, Option<String>)> = Vec::new();
                loop {
                    let last = done.load(Ordering::SeqCst);
                    // PROJECT_BUSY is no state: the caller asks again.
                    if let Ok((_, containers)) = daemon.status_snapshot(Some(&path)).await {
                        let api = containers.into_iter().find(|row| row.container == "api");
                        let now = api.map(|row| (row.state, row.last_error)).unwrap();
                        if seen.last() != Some(&now) {
                            seen.push(now);
                        }
                    }
                    if last {
                        return seen;
                    }
                    tokio::task::yield_now().await;
                }
            }
        }));
        tokio::task::yield_now().await;
        let restart = crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.clone(),
                daemon.restart(Some(&path), None, "restart".into()),
            )
            .await
            .unwrap();
        done.store(true, Ordering::SeqCst);
        let seen = reader.await.unwrap();
        assert!(
            !seen.iter().any(|(state, _)| *state == ChildStatus::Stopped),
            "{seen:?} {restart:?}"
        );
        let (state, error) = seen.last().unwrap();
        assert_eq!(*state, ChildStatus::Failed, "{seen:?}");
        assert!(error.is_some(), "{seen:?}");
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn foreground_startup_skips_preparation_after_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        // A latched shutdown must win even over a missing compose file.
        let path = dir.path().join("worker-compose.yaml");
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("cancel-before-prepare-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let (_sender, receiver) = tokio::sync::watch::channel(true);

        let result = daemon
            .up_until_shutdown(
                Some(&path),
                None,
                "cancel-before-prepare".to_string(),
                crate::shutdown::ShutdownSignal::from_receiver(receiver),
                false,
            )
            .await
            .unwrap();

        assert!(result.is_none());
    }

    #[tokio::test]
    async fn foreground_startup_cancels_while_waiting_for_the_mutation_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("cancel-mutation-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let _mutation = daemon.lock_mutation(&path, "compose::add", "test").await;
        let (sender, receiver) = tokio::sync::watch::channel(false);
        let up = daemon.up_until_shutdown(
            Some(&path),
            None,
            "cancel-mutation".to_string(),
            crate::shutdown::ShutdownSignal::from_receiver(receiver),
            false,
        );
        tokio::pin!(up);
        assert!(futures::poll!(up.as_mut()).is_pending());
        sender.send(true).unwrap();

        let result = tokio::time::timeout(std::time::Duration::from_secs(1), up)
            .await
            .expect("shutdown must not wait for the mutation lock")
            .unwrap();

        assert!(result.is_none());
    }

    #[tokio::test]
    async fn foreground_startup_preserves_missing_lock_when_project_load_is_cancelled() {
        assert_cancelled_project_load_preserves_lock(None).await;
    }

    #[tokio::test]
    async fn foreground_startup_preserves_existing_lock_when_project_load_is_cancelled() {
        // Preparation would prune this undeclared package and replace the lock.
        let previous = serde_yaml::to_string(&serde_json::json!({
            "version": 1,
            "containers": {
                "removed": {
                    "worker": "package://example.invalid/removed",
                    "requested": "1.0.0",
                    "resolved": {
                        "name": "removed",
                        "registry": "https://example.invalid",
                        "version": "1.0.0",
                        "type": "binary",
                        "artifacts": {
                            "test-target": {
                                "url": "https://example.invalid/artifact",
                                "sha256": "a".repeat(64)
                            }
                        }
                    }
                }
            }
        }))
        .unwrap();
        assert_cancelled_project_load_preserves_lock(Some(&previous)).await;
    }

    async fn assert_cancelled_project_load_preserves_lock(previous: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  worker:\n    worker: path://.\n    scripts: { run: echo ready }\n",
        )
        .unwrap();
        let lock_path = crate::lockfile::lock_path(&path);
        if let Some(text) = previous {
            std::fs::write(&lock_path, text).unwrap();
        }
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("cancel-project-load-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let (sender, receiver) = tokio::sync::watch::channel(false);
        {
            // No packages need resolving: the first pending await is the
            // project map lock, after a changed lock candidate is prepared.
            let _projects = daemon.projects.lock().await;
            let up = daemon.up_until_shutdown(
                Some(&path),
                None,
                "cancel-project-load".to_string(),
                crate::shutdown::ShutdownSignal::from_receiver(receiver),
                false,
            );
            tokio::pin!(up);
            let polled = futures::poll!(up.as_mut());
            assert!(
                polled.is_pending(),
                "startup must wait for the project: {polled:?}"
            );
            sender.send(true).unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(1), up)
                .await
                .expect("shutdown must not wait for project loading")
                .unwrap();
            assert!(result.is_none());
        }
        match previous {
            Some(text) => assert_eq!(std::fs::read_to_string(&lock_path).unwrap(), text),
            None => assert!(!lock_path.exists()),
        }
        assert!(daemon.loaded().await.is_empty());

        // A subsequent attempt must still commit the prepared lock and load
        // the project once the contended lock is available again.
        let _mutation = daemon.lock_mutation(&path, "compose::add", "test").await;
        daemon
            .prepare_start_project(&path, false, &daemon.shutdown.signal())
            .await
            .unwrap();
        let lock: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&lock_path).unwrap()).unwrap();
        assert!(lock["containers"].as_mapping().unwrap().is_empty());
        assert!(lock.get("graphs").is_none());
        assert_eq!(daemon.loaded().await.len(), 1);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn foreground_startup_cancels_an_in_flight_download() {
        assert_download_cancelled(false).await;
    }

    #[tokio::test]
    async fn frozen_foreground_startup_cancels_an_in_flight_download() {
        assert_download_cancelled(true).await;
    }

    async fn assert_download_cancelled(frozen: bool) {
        use std::time::Duration;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

        let server = MockServer::start().await;
        let downloading = Arc::new(tokio::sync::Notify::new());
        let started = Arc::clone(&downloading);
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact"))
            .respond_with(move |_: &wiremock::Request| {
                started.notify_one();
                ResponseTemplate::new(200).set_delay(Duration::from_secs(30))
            })
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        // A unique registry gives this fixture a cold cache without changing
        // process-wide HOME or depending on the operator's installed packages.
        let host = format!("cancel-{}.invalid", uuid::Uuid::new_v4());
        let worker = format!("package://{host}/worker");
        std::fs::write(
            &path,
            format!("containers:\n  worker:\n    worker: {worker}\n    version: '1.0.0'\n"),
        )
        .unwrap();
        let lock = serde_json::json!({
            "version": 1,
            "containers": {
                "worker": {
                    "worker": worker,
                    "requested": "1.0.0",
                    "resolved": {
                        "name": "worker",
                        "registry": format!("https://{host}"),
                        "version": "1.0.0",
                        "type": "binary",
                        "artifacts": {
                            (crate::registry::host_target()): {
                                "url": format!("{}/artifact", server.uri()),
                                "sha256": "a".repeat(64)
                            }
                        }
                    }
                }
            }
        });
        let lock_path = crate::lockfile::lock_path(&path);
        let before = serde_yaml::to_string(&lock).unwrap();
        std::fs::write(&lock_path, &before).unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("cancel-download-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let (sender, receiver) = tokio::sync::watch::channel(false);
        let up = daemon.up_until_shutdown(
            Some(&path),
            None,
            "cancel-download".to_string(),
            crate::shutdown::ShutdownSignal::from_receiver(receiver),
            frozen,
        );
        {
            tokio::pin!(up);
            tokio::select! {
                result = &mut up => panic!("startup ended before downloading: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(5), downloading.notified()) => {
                    result.expect("the artifact download should start");
                }
            }
            sender.send(true).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(1), &mut up)
                .await
                .expect("shutdown must not wait for the download response")
                .unwrap();
            assert!(result.is_none());
        }
        assert_eq!(std::fs::read_to_string(lock_path).unwrap(), before);
        assert!(daemon.loaded().await.is_empty());
        let _mutation = tokio::time::timeout(
            Duration::from_secs(1),
            daemon.lock_mutation(&path, "compose::add", "test"),
        )
        .await
        .expect("cancelled preparation must release the mutation lock");
        daemon.shutdown().await;
    }

    #[test]
    fn update_without_workers_selects_packages_with_their_declared_references() {
        let tmp = tempfile::tempdir().unwrap();
        let compose = crate::ComposeFile::parse(
            r#"
containers:
  database:
    worker: package://private.example/team/state
    version: '1.0.0'
  api:
    worker: path://.
    scripts:
      run: ./api
  cache:
    worker: package://api.workers.iii.dev/cache
    version: '2.0.0'
    start_after: [database]
"#,
            tmp.path().join("worker-compose.yaml"),
        )
        .unwrap();

        let selected =
            workers_to_update(&compose, &[], &BTreeSet::new(), &BTreeMap::new()).unwrap();

        assert_eq!(
            selected,
            vec![
                crate::edit::NewContainer {
                    key: "database".to_string(),
                    source: crate::edit::Source::Package {
                        reference: "private.example/team/state".to_string(),
                        version: Some("latest".to_string()),
                    },
                    start_after: Vec::new(),
                    fields: serde_yaml::Mapping::new(),
                },
                crate::edit::NewContainer {
                    key: "cache".to_string(),
                    source: crate::edit::Source::Package {
                        reference: "api.workers.iii.dev/cache".to_string(),
                        version: Some("latest".to_string()),
                    },
                    start_after: vec!["database".to_string()],
                    fields: serde_yaml::Mapping::new(),
                },
            ]
        );
    }

    #[test]
    fn update_with_a_worker_keeps_the_explicit_selection_and_version() {
        let compose = crate::ComposeFile::parse(
            "containers:\n  state:\n    worker: package://state\n    version: '1.0.0'\n  cache:\n    worker: package://cache\n    version: '2.0.0'\n",
            Path::new("worker-compose.yaml"),
        )
        .unwrap();

        let selected = workers_to_update(
            &compose,
            &["state@1.2.3".to_string()],
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(
            selected,
            vec![crate::edit::parse_worker("state@1.2.3").unwrap()]
        );
    }

    fn package(name: &str) -> crate::edit::NewContainer {
        crate::edit::NewContainer {
            key: name.to_string(),
            source: crate::edit::Source::Package {
                reference: name.to_string(),
                version: None,
            },
            start_after: Vec::new(),
            fields: serde_yaml::Mapping::new(),
        }
    }

    #[test]
    fn update_without_a_selector_keeps_the_declared_tag() {
        assert_eq!(update_selector(None, "next"), "next");
    }

    #[test]
    fn graph_update_removes_only_nodes_no_root_still_owns() {
        let previous = BTreeMap::from([
            (
                "api".to_string(),
                BTreeSet::from(["api".to_string(), "state".to_string(), "queue".to_string()]),
            ),
            (
                "jobs".to_string(),
                BTreeSet::from(["jobs".to_string(), "queue".to_string()]),
            ),
        ]);
        let replacements = BTreeMap::from([(
            "api".to_string(),
            BTreeSet::from(["api".to_string(), "cache".to_string()]),
        )]);

        assert_eq!(
            stale_graph_members(&previous, &replacements),
            BTreeSet::from(["state".to_string()])
        );
    }

    #[test]
    fn graph_members_include_local_dependency_boundaries() {
        let mut api = package("api");
        api.start_after = vec!["local-state".to_string()];

        assert_eq!(
            graph_members_for_root(&[api], "api"),
            BTreeSet::from(["api".to_string(), "local-state".to_string()])
        );
    }

    const MARKED: &str = "  # added by compose::add\n";

    #[test]
    fn update_without_workers_lets_generated_dependencies_follow_their_dependents() {
        let tmp = tempfile::tempdir().unwrap();
        let text = format!(
            "containers:\n{MARKED}  api:\n    worker: package://api\n    version: '1.0.0'\n\
             {MARKED}  state:\n    worker: package://state\n    version: '0.22.0'\n\
             {MARKED}  orphan:\n    worker: package://orphan\n    version: '1.0.0'\n\
             \x20 cache:\n    worker: package://cache\n    version: latest\n    start_after: [queue]\n\
             {MARKED}  queue:\n    worker: package://queue\n    version: '2.0.0'\n"
        );
        let compose =
            crate::ComposeFile::parse(&text, tmp.path().join("worker-compose.yaml")).unwrap();
        let graphs = BTreeMap::from([(
            "api".to_string(),
            BTreeSet::from(["api".to_string(), "state".to_string()]),
        )]);

        let generated = generated_dependencies(&text, &compose, &graphs).unwrap();
        let selected = workers_to_update(&compose, &[], &generated, &graphs).unwrap();

        assert_eq!(
            generated,
            BTreeSet::from([
                "orphan".to_string(),
                "queue".to_string(),
                "state".to_string()
            ])
        );
        assert_eq!(
            selected
                .iter()
                .map(|worker| worker.key.as_str())
                .collect::<Vec<_>>(),
            vec!["api", "orphan", "cache"]
        );
    }

    #[test]
    fn update_removes_only_generated_containers_nothing_still_needs() {
        let tmp = tempfile::tempdir().unwrap();
        // The edges compose::add writes: the root lists its dependencies.
        let text = format!(
            "containers:\n{MARKED}  api:\n    worker: package://api\n    version: latest\n    start_after: [old-dep, kept-dep]\n\
             {MARKED}  old-dep:\n    worker: package://old-dep\n    version: '1.0.0'\n    start_after: [old-sub]\n\
             {MARKED}  old-sub:\n    worker: package://old-sub\n    version: '1.0.0'\n\
             {MARKED}  kept-dep:\n    worker: package://kept-dep\n    version: '1.0.0'\n\
             \x20 cache:\n    worker: package://cache\n    version: latest\n    start_after: [kept-dep]\n"
        );
        let compose =
            crate::ComposeFile::parse(&text, tmp.path().join("worker-compose.yaml")).unwrap();
        let previous = BTreeMap::from([(
            "api".to_string(),
            BTreeSet::from([
                "api".to_string(),
                "old-dep".to_string(),
                "old-sub".to_string(),
                "kept-dep".to_string(),
            ]),
        )]);
        // The new release of api needs none of them.
        let api = crate::edit::NewContainer {
            key: "api".to_string(),
            source: crate::edit::Source::Package {
                reference: "api".to_string(),
                version: Some("latest".to_string()),
            },
            start_after: Vec::new(),
            fields: serde_yaml::Mapping::new(),
        };
        let plan = crate::dependencies::Plan {
            selections: BTreeMap::new(),
            containers: vec![api.clone()],
            aliases: Vec::new(),
            selected_versions: BTreeMap::from([("api".to_string(), "2.0.0".to_string())]),
            resolved_releases: BTreeMap::new(),
        };

        let edit = apply_update_plan(&text, &compose, &previous, &[api], plan).unwrap();
        let edited =
            crate::ComposeFile::parse(&edit.edited, tmp.path().join("worker-compose.yaml"))
                .unwrap();

        assert_ne!(edit.edited, text);
        assert_eq!(
            edited
                .containers
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["api", "kept-dep", "cache"],
            "{}",
            edit.edited
        );
        assert_eq!(edited.containers["api"].start_after, vec!["kept-dep"]);
        assert_eq!(edited.containers["cache"].start_after, vec!["kept-dep"]);
        assert_eq!(
            edit.resolved_graphs["api"],
            BTreeSet::from(["api".to_string()])
        );
    }

    #[test]
    fn update_keeps_an_operator_owned_dependency_dropped_from_the_registry_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("worker-compose.yaml");
        // The operator adopted this dependency by removing its generated marker.
        // Its old registry membership alone must not make it removable.
        let generated_text = format!(
            "containers:\n  api:\n    worker: package://api\n    version: latest\n\
             \x20   start_after: [owned-dep]\n\
             {MARKED}  owned-dep:\n    worker: package://owned-dep\n    version: '1.0.0'\n"
        );
        let text = generated_text.replace(MARKED, "");
        let compose = crate::ComposeFile::parse(&text, &path).unwrap();
        let previous = BTreeMap::from([(
            "api".to_string(),
            BTreeSet::from(["api".to_string(), "owned-dep".to_string()]),
        )]);
        let api = crate::edit::NewContainer {
            key: "api".to_string(),
            source: crate::edit::Source::Package {
                reference: "api".to_string(),
                version: Some("latest".to_string()),
            },
            start_after: Vec::new(),
            fields: serde_yaml::Mapping::new(),
        };
        let plan = crate::dependencies::Plan {
            selections: BTreeMap::new(),
            containers: vec![api.clone()],
            aliases: Vec::new(),
            selected_versions: BTreeMap::from([("api".to_string(), "2.0.0".to_string())]),
            resolved_releases: BTreeMap::new(),
        };

        let edit = apply_update_plan(&text, &compose, &previous, &[api], plan).unwrap();
        let edited = crate::ComposeFile::parse(&edit.edited, &path).unwrap();

        assert!(edited.containers.contains_key("owned-dep"));
        assert_eq!(edited.containers["api"].start_after, vec!["owned-dep"]);
        assert!(!edit.resolved_graphs["api"].contains("owned-dep"));
        assert_eq!(edit.edited, text);
    }

    fn registry_node(name: &str, version: &str) -> crate::registry::Node {
        crate::registry::Node {
            name: name.to_string(),
            version: version.to_string(),
            kind: "binary".to_string(),
            artifact_digest: Some("a".repeat(64)),
            ..Default::default()
        }
    }

    /// Registry graphs for the provider chain of the harness template.
    fn provider_chain_graph(root: &str) -> crate::registry::Graph {
        let edges = [
            ("provider-anthropic", "state"),
            ("provider-anthropic", "llm-router"),
            ("llm-router", "state"),
        ];
        let members: &[&str] = match root {
            "state" => &["state"],
            "llm-router" => &["llm-router", "state"],
            _ => &["provider-anthropic", "llm-router", "state"],
        };
        let version = |name: &str| match name {
            "state" => "0.23.0",
            "llm-router" => "1.5.0",
            _ => "1.3.0",
        };
        crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: members
                .iter()
                .map(|name| registry_node(name, version(name)))
                .collect(),
            edges: edges
                .iter()
                .filter(|(from, _)| members.contains(from))
                .map(|(from, to)| (from.to_string(), to.to_string()))
                .collect(),
        }
    }

    #[tokio::test]
    async fn update_without_workers_declares_a_requested_shared_dependency_once() {
        let tmp = tempfile::tempdir().unwrap();
        let text = concat!(
            "containers:\n",
            "  state:\n    worker: package://state\n    version: \"latest\"\n",
            "    working_dir: .\n    config_name: state\n",
            "  llm-router:\n    worker: package://llm-router\n    version: \"latest\"\n",
            "    start_after: [state]\n    env_file: ['./.env']\n",
            "  provider-anthropic:\n    worker: package://provider-anthropic\n",
            "    version: \"latest\"\n    start_after: [state, llm-router]\n    env_file: ['./.env']\n",
        );
        let compose =
            crate::ComposeFile::parse(text, tmp.path().join("worker-compose.yaml")).unwrap();
        let graphs = BTreeMap::new();
        let generated = generated_dependencies(text, &compose, &graphs).unwrap();
        let asked = workers_to_update(&compose, &[], &generated, &graphs).unwrap();
        let (roots, unchanged) = update_roots(&compose, &asked).unwrap();
        assert!(!unchanged);
        assert_eq!(roots.len(), 3);

        let plan = crate::dependencies::plan_with(
            &compose,
            &roots,
            &crate::dependencies::Policy::Update { generated },
            |key, _, _, _| async move { Ok::<_, ComposeError>(provider_chain_graph(&key)) },
            |key, _, _, _| async move {
                Err::<crate::registry::Node, _>(ComposeError::InvalidWorkerSpec {
                    spec: key,
                    reason: "this test has no registry".to_string(),
                })
            },
        )
        .await
        .expect("a worker both requested and needed by another request is declared once");
        let edit = apply_update_plan(text, &compose, &graphs, &roots, plan).unwrap();

        assert_eq!(edit.edited, text);
        assert_eq!(
            edit.selected_versions,
            BTreeMap::from([
                ("llm-router".to_string(), "1.5.0".to_string()),
                ("provider-anthropic".to_string(), "1.3.0".to_string()),
                ("state".to_string(), "0.23.0".to_string()),
            ])
        );
        assert_eq!(
            edit.resolved_graphs["provider-anthropic"],
            BTreeSet::from([
                "llm-router".to_string(),
                "provider-anthropic".to_string(),
                "state".to_string()
            ])
        );
    }

    #[tokio::test]
    async fn update_preserves_operator_path_edges_on_roots_and_unchanged_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("local-db")).unwrap();
        let path = tmp.path().join("worker-compose.yaml");
        let text = concat!(
            "containers:\n",
            "  api:\n    worker: package://api.workers.iii.dev/api\n    version: latest\n",
            "    start_after: [local-db, shell] # operator ordering\n",
            "  shell:\n    worker: package://api.workers.iii.dev/shell\n    version: latest\n",
            "    start_after: [local-db, helper] # also required outside the registry graph\n",
            "  helper:\n    worker: package://api.workers.iii.dev/helper\n    version: '1.0.0'\n",
            "  local-db:\n    worker: path://./local-db\n",
        );
        let compose = crate::ComposeFile::parse(text, &path).unwrap();
        let graphs = BTreeMap::new();
        let asked =
            workers_to_update(&compose, &["api".to_string()], &BTreeSet::new(), &graphs).unwrap();
        let (roots, _) = update_roots(&compose, &asked).unwrap();
        let plan = crate::dependencies::plan_with(
            &compose,
            &roots,
            &crate::dependencies::Policy::Update {
                generated: BTreeSet::new(),
            },
            |key, _, _, _| async move {
                assert_eq!(key, "api");
                Ok(crate::registry::Graph {
                    selections: BTreeMap::new(),
                    root: None,
                    nodes: vec![
                        registry_node("api", "1.0.0"),
                        registry_node("shell", "1.0.0"),
                        registry_node("helper", "1.0.0"),
                    ],
                    edges: vec![
                        ("api".to_string(), "shell".to_string()),
                        ("shell".to_string(), "helper".to_string()),
                    ],
                })
            },
            |key, _, _, _| async move {
                assert!(matches!(key.as_str(), "shell" | "helper"));
                // Existing declarations resolve to the same releases as the graph.
                Ok(registry_node(&key, "1.0.0"))
            },
        )
        .await
        .unwrap();

        let shell = plan.containers.iter().find(|c| c.key == "shell").unwrap();
        assert_eq!(shell.start_after, vec!["helper"]);
        assert!(!plan.selected_versions.contains_key("shell"));
        // The planner supplies registry edges. The editor must retain the
        // operator's extra edges for both this dependency and the root.
        let edit = apply_update_plan(text, &compose, &graphs, &roots, plan).unwrap();
        let edited = crate::ComposeFile::parse(&edit.edited, &path).unwrap();
        assert_eq!(
            edited.containers["api"].start_after,
            vec!["local-db", "shell"]
        );
        assert_eq!(
            edited.containers["shell"].start_after,
            vec!["local-db", "helper"]
        );
        assert_eq!(edit.edited, text);
        assert!(!runtime_topology_changed(&compose, &edited));
    }

    #[tokio::test]
    async fn update_cycle_names_the_origin_of_each_edge() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("worker-compose.yaml");
        let text = concat!(
            "containers:\n",
            "  ade:\n    worker: package://ade\n    version: latest\n",
            "    start_after: [harness]\n",
            "  harness:\n    worker: package://harness\n    version: latest\n",
        );
        let compose = crate::ComposeFile::parse(text, &path).unwrap();
        let graphs = BTreeMap::new();
        let asked = workers_to_update(
            &compose,
            &["harness".to_string()],
            &BTreeSet::new(),
            &graphs,
        )
        .unwrap();
        let (roots, _) = update_roots(&compose, &asked).unwrap();
        let plan = crate::dependencies::plan_with(
            &compose,
            &roots,
            &crate::dependencies::Policy::Update {
                generated: BTreeSet::new(),
            },
            |_, _, _, _| async move {
                Ok(crate::registry::Graph {
                    selections: BTreeMap::new(),
                    root: None,
                    nodes: vec![
                        registry_node("harness", "1.11.6"),
                        registry_node("ade", "1.16.0"),
                    ],
                    edges: vec![("harness".to_string(), "ade".to_string())],
                })
            },
            |key, _, _, _| async move { Ok(registry_node(&key, "1.16.0")) },
        )
        .await
        .unwrap();
        let resolved = resolved_edges(&plan);
        let edit = apply_update_plan(text, &compose, &graphs, &roots, plan).unwrap();

        let error = crate::ComposeFile::parse(&edit.edited, &path)
            .map_err(|error| explain_update_cycle(error, &compose, &path, &resolved))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "dependency cycle: ade -> harness -> ade (ade -> harness: start_after in \
             worker-compose.yaml, not required by ade@1.16.0; harness -> ade: required by \
             harness@1.11.6). To break it, remove harness from ade's start_after in \
             worker-compose.yaml"
        );
    }

    /// Plans an update of `worker` against a registry whose graph for it has
    /// `nodes` and `edges`, and whose other releases resolve to `1.16.0`.
    async fn plan_update_of(
        compose: &crate::ComposeFile,
        worker: &str,
        nodes: Vec<crate::registry::Node>,
        edges: Vec<(String, String)>,
    ) -> Result<(Vec<crate::edit::NewContainer>, crate::dependencies::Plan)> {
        let graphs = BTreeMap::new();
        let asked = workers_to_update(compose, &[worker.to_string()], &BTreeSet::new(), &graphs)?;
        let (roots, _) = update_roots(compose, &asked)?;
        let plan = crate::dependencies::plan_with(
            compose,
            &roots,
            &crate::dependencies::Policy::Update {
                generated: BTreeSet::new(),
            },
            move |_, _, _, _| {
                let graph = crate::registry::Graph {
                    selections: BTreeMap::new(),
                    root: None,
                    nodes: nodes.clone(),
                    edges: edges.clone(),
                };
                async move { Ok(graph) }
            },
            |key, _, _, _| async move { Ok(registry_node(&key, "1.16.0")) },
        )
        .await?;
        Ok((roots, plan))
    }

    #[tokio::test]
    async fn update_cycle_hint_removes_the_edge_a_resolved_release_does_not_need() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("worker-compose.yaml");
        // `a` is outside the update, so its pinned release may still need `b`.
        // `c` is resolved by it, and its release needs nothing.
        let text = concat!(
            "containers:\n",
            "  a:\n    worker: package://a\n    version: '1.0.0'\n    start_after: [b]\n",
            "  b:\n    worker: package://b\n    version: latest\n",
            "  c:\n    worker: package://c\n    version: latest\n    start_after: [a]\n",
        );
        let compose = crate::ComposeFile::parse(text, &path).unwrap();
        let (roots, plan) = plan_update_of(
            &compose,
            "b",
            vec![registry_node("b", "2.0.0"), registry_node("c", "1.16.0")],
            vec![("b".to_string(), "c".to_string())],
        )
        .await
        .unwrap();
        let resolved = resolved_edges(&plan);
        let edit = apply_update_plan(text, &compose, &BTreeMap::new(), &roots, plan).unwrap();

        let error = crate::ComposeFile::parse(&edit.edited, &path)
            .map_err(|error| explain_update_cycle(error, &compose, &path, &resolved))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "dependency cycle: a -> b -> c -> a (a -> b: start_after in worker-compose.yaml; \
             b -> c: required by b@2.0.0; c -> a: start_after in worker-compose.yaml, not \
             required by c@1.16.0). To break it, remove a from c's start_after in \
             worker-compose.yaml"
        );
    }

    #[tokio::test]
    async fn update_cycle_without_a_resolved_edge_names_every_compose_file_edge() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("worker-compose.yaml");
        let text = concat!(
            "containers:\n",
            "  a:\n    worker: package://a\n    version: latest\n    start_after: [b]\n",
            "  b:\n    worker: package://b\n    version: latest\n",
        );
        let compose = crate::ComposeFile::parse(text, &path).unwrap();
        let (roots, plan) = plan_update_of(
            &compose,
            "b",
            vec![registry_node("b", "2.0.0"), registry_node("a", "1.16.0")],
            vec![("b".to_string(), "a".to_string())],
        )
        .await
        .unwrap();
        let mut resolved = resolved_edges(&plan);
        // As if `a` were left to its own pin: nothing says its release can do
        // without `b`.
        resolved.remove("a");
        let edit = apply_update_plan(text, &compose, &BTreeMap::new(), &roots, plan).unwrap();

        let error = crate::ComposeFile::parse(&edit.edited, &path)
            .map_err(|error| explain_update_cycle(error, &compose, &path, &resolved))
            .unwrap_err();

        assert!(
            error.to_string().ends_with(
                "To break it, once the container no longer needs it, remove b from a's \
                 start_after in worker-compose.yaml"
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn an_update_cycle_escapes_control_characters_in_the_file_name() {
        let tmp = tempfile::tempdir().unwrap();
        // A name that would clear the screen if printed verbatim.
        let path = tmp.path().join("worker\u{1b}[2J.yaml");
        let text = concat!(
            "containers:\n",
            "  ade:\n    worker: package://ade\n    version: latest\n",
            "    start_after: [harness]\n",
            "  harness:\n    worker: package://harness\n    version: latest\n",
        );
        let compose = crate::ComposeFile::parse(text, &path).unwrap();
        let (roots, plan) = plan_update_of(
            &compose,
            "harness",
            vec![
                registry_node("harness", "1.11.6"),
                registry_node("ade", "1.16.0"),
            ],
            vec![("harness".to_string(), "ade".to_string())],
        )
        .await
        .unwrap();
        let resolved = resolved_edges(&plan);
        let edit = apply_update_plan(text, &compose, &BTreeMap::new(), &roots, plan).unwrap();

        let message = crate::ComposeFile::parse(&edit.edited, &path)
            .map_err(|error| explain_update_cycle(error, &compose, &path, &resolved))
            .unwrap_err()
            .to_string();

        assert!(!message.contains('\u{1b}'), "{message:?}");
        assert!(
            message.contains("start_after in worker\\u{1b}[2J.yaml"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn an_update_cycle_names_a_custom_registry_by_its_effective_host() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("worker-compose.yaml");
        let text = concat!(
            "containers:\n",
            "  ade:\n    worker: package://registry.example.test/ade\n    version: latest\n",
            "    start_after: [harness]\n",
            "  harness:\n    worker: package://registry.example.test/harness\n",
            "    version: latest\n",
        );
        let compose = crate::ComposeFile::parse(text, &path).unwrap();
        let (roots, plan) = plan_update_of(
            &compose,
            "harness",
            vec![
                registry_node("harness", "1.11.6"),
                registry_node("ade", "1.16.0"),
            ],
            vec![("harness".to_string(), "ade".to_string())],
        )
        .await
        .unwrap();
        let resolved = resolved_edges(&plan);
        let edit = apply_update_plan(text, &compose, &BTreeMap::new(), &roots, plan).unwrap();

        let error = crate::ComposeFile::parse(&edit.edited, &path)
            .map_err(|error| explain_update_cycle(error, &compose, &path, &resolved))
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("harness -> ade: required by registry.example.test/harness@1.11.6"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_cycle_inside_the_registry_graph_names_each_release() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("worker-compose.yaml");
        let text = concat!(
            "containers:\n",
            "  harness:\n    worker: package://harness\n    version: latest\n",
            "  ade:\n    worker: package://ade\n    version: latest\n",
        );
        let compose = crate::ComposeFile::parse(text, &path).unwrap();

        let error = plan_update_of(
            &compose,
            "harness",
            vec![
                registry_node("harness", "1.11.6"),
                registry_node("ade", "1.16.0"),
                registry_node("tool", "1.0.0"),
            ],
            vec![
                ("harness".to_string(), "ade".to_string()),
                ("harness".to_string(), "tool".to_string()),
                ("ade".to_string(), "harness".to_string()),
            ],
        )
        .await
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "dependency cycle: ade -> harness -> ade (ade -> harness: required by \
             ade@1.16.0; harness -> ade: required by harness@1.11.6)"
        );
    }

    /// A registry that answers each worker's resolve with one host binary, by worker and
    /// selector: `(worker, selector, version)`, where a `None` selector answers every one.
    async fn release_registry(releases: &[(&str, Option<&str>, &str)]) -> wiremock::MockServer {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        for (worker, selector, version) in releases {
            let mut body = serde_json::json!({ "worker": worker });
            if let Some(selector) = selector {
                body["version"] = (*selector).into();
            }
            Mock::given(matchers::method("POST"))
                .and(matchers::path("/resolve"))
                .and(matchers::body_partial_json(body))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "graph": [{
                        "name": worker,
                        "version": version,
                        "type": "binary",
                        "binaries": { (crate::registry::host_target()): {
                            // One digest per release: the same digest is the same package.
                            "sha256": format!("{:0>64}", version.replace('.', "")),
                            "url": format!("{}/{worker}-{version}.tar.gz", server.uri()),
                        }},
                    }],
                    "edges": [],
                })))
                .mount(&server)
                .await;
        }
        server
    }

    #[tokio::test]
    async fn update_check_answers_what_the_update_would_move_and_changes_nothing() {
        use crate::update_plan::{StayReason, WorkerChange};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        let text = "containers:\n  tool: {worker: package://tool, version: ^1}\n  pinned: {worker: package://pinned, version: 2.0.0}\n  app: {worker: path://./app, scripts: {build: '', run: ./app}}\n";
        std::fs::create_dir(dir.path().join("app")).unwrap();
        std::fs::write(&path, text).unwrap();
        let installed =
            release_registry(&[("tool", None, "1.1.0"), ("pinned", None, "2.0.0")]).await;
        crate::registry::TEST_REGISTRY
            .scope(installed.uri(), async {
                let mut compose = crate::ComposeFile::parse(text, &path).unwrap();
                crate::lockfile::prepare_metadata(&mut compose, &BTreeSet::new())
                    .await
                    .unwrap()
                    .write_if_changed()
                    .unwrap();
            })
            .await;
        let lock = std::fs::read(crate::lockfile::lock_path(&path)).unwrap();
        let released = release_registry(&[
            ("tool", None, "1.2.0"),
            ("pinned", Some("2.0.0"), "2.0.0"),
            ("pinned", Some("latest"), "2.1.0"),
        ])
        .await;
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("update-check-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let cache = tempfile::tempdir().unwrap();
        let (named, every) = crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(released.uri(), async {
                    let named = daemon
                        .update_check(Some(&path), &["tool".into(), "pinned".into()])
                        .await;
                    let every = daemon.update_check(Some(&path), &[]).await;
                    (named, every)
                }),
            )
            .await;
        // A change in flight does not hold the check up, and the check does not hold it up.
        let held = daemon
            .lock_mutation(&path, "compose::update", "update-1")
            .await;
        let beside = crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(
                    released.uri(),
                    daemon.update_check(Some(&path), &["tool".into()]),
                ),
            )
            .await
            .unwrap();
        let tool = beside.workers.iter().find(|worker| worker.worker == "tool");
        assert_eq!(tool.map(|tool| tool.change), Some(WorkerChange::Update));
        drop(held);
        daemon.shutdown().await;

        let named = named.unwrap();
        assert!(named.lock_changed && named.restart, "{named:?}");
        let entry = |plan: &crate::update_plan::UpdatePlan, key: &str| {
            plan.workers
                .iter()
                .find(|worker| worker.worker == key)
                .cloned()
                .unwrap_or_else(|| panic!("{key} is not in {plan:?}"))
        };
        let tool = entry(&named, "tool");
        assert_eq!(tool.change, WorkerChange::Update);
        assert_eq!(
            (
                tool.from.as_deref(),
                tool.to.as_deref(),
                tool.selector.as_deref()
            ),
            (Some("1.1.0"), Some("1.2.0"), Some("^1"))
        );
        let pinned = entry(&named, "pinned");
        assert_eq!(
            (pinned.change, pinned.reason),
            (WorkerChange::None, Some(StayReason::Pinned))
        );
        assert_eq!(entry(&named, "app").reason, Some(StayReason::Path));

        // Every package moves to latest, the pin too, and the file says so from then on: the
        // plan names the selector the update would replace.
        let every = every.unwrap();
        assert!(every.file_changed, "{every:?}");
        let tool = entry(&every, "tool");
        assert_eq!(
            (tool.change, tool.to.as_deref(), tool.selector.as_deref()),
            (WorkerChange::Update, Some("1.2.0"), Some("latest"))
        );
        let pinned = entry(&every, "pinned");
        assert_eq!(pinned.change, WorkerChange::Update, "{every:?}");
        assert_eq!(
            (pinned.from.as_deref(), pinned.to.as_deref()),
            (Some("2.0.0"), Some("2.1.0"))
        );
        assert_eq!(
            (pinned.selector.as_deref(), pinned.selector_from.as_deref()),
            (Some("latest"), Some("2.0.0"))
        );

        // Nothing was written, downloaded or installed.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(
            std::fs::read(crate::lockfile::lock_path(&path)).unwrap(),
            lock
        );
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);
        // The artifacts are served by the registry mock itself, so a download would show here.
        let requests = released.received_requests().await.unwrap();
        assert!(requests.iter().all(|request| request.method == "POST"));
    }

    /// iii fx: an update that would only record the author of a package says so: the lock changes
    /// and no worker moves. With the author in the lock, the check answers that nothing changes.
    #[tokio::test]
    async fn update_check_tells_that_an_update_would_record_the_author() {
        use crate::update_plan::{StayReason, WorkerChange};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let registry = |author: Option<&'static str>| async move {
            let server = MockServer::start().await;
            let mut node = serde_json::json!({
                "name": "tool", "version": "1.1.0", "type": "binary",
                "binaries": { (crate::registry::host_target()): {
                    "sha256": "a".repeat(64), "url": "https://example.test/tool"
                }},
            });
            if let Some(handle) = author {
                node["author"] = serde_json::json!({ "handle": handle });
            }
            Mock::given(matchers::method("POST"))
                .and(matchers::path("/resolve"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({ "graph": [node], "edges": [] })),
                )
                .mount(&server)
                .await;
            server
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        let text = "containers:\n  tool: {worker: package://tool, version: 1.1.0}\n";
        std::fs::write(&path, text).unwrap();
        let locked = |author: Option<&'static str>| {
            let path = path.clone();
            async move {
                let _ = std::fs::remove_file(crate::lockfile::lock_path(&path));
                let server = registry(author).await;
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), async {
                        let mut compose = crate::ComposeFile::parse(text, &path).unwrap();
                        let mut prepared =
                            crate::lockfile::prepare_metadata(&mut compose, &BTreeSet::new())
                                .await
                                .unwrap();
                        // As an add or an update leaves it: only the author can differ.
                        prepared.replace_graph("tool", BTreeSet::from(["tool".to_string()]));
                        prepared.write_if_changed().unwrap();
                    })
                    .await;
            }
        };
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("update-check-author-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let released = registry(Some("acme")).await;
        for (before, records) in [(None, true), (Some("acme"), false)] {
            locked(before).await;
            let lock = std::fs::read(crate::lockfile::lock_path(&path)).unwrap();
            let plan = crate::registry::TEST_REGISTRY
                .scope(
                    released.uri(),
                    daemon.update_check(Some(&path), &["tool".into()]),
                )
                .await
                .unwrap();
            assert_eq!(
                (
                    plan.changed,
                    plan.lock_changed,
                    plan.file_changed,
                    plan.restart
                ),
                (records, records, false, false),
                "{before:?}: {plan:?}"
            );
            let tool = &plan.workers[0];
            assert_eq!(
                (tool.change, tool.reason),
                (WorkerChange::None, Some(StayReason::Pinned)),
                "{before:?}: {plan:?}"
            );
            assert_eq!(
                std::fs::read(crate::lockfile::lock_path(&path)).unwrap(),
                lock
            );
        }
        daemon.shutdown().await;
    }

    #[test]
    fn update_without_a_selector_keeps_an_exact_version() {
        assert_eq!(update_selector(None, "0.22.8"), "0.22.8");
    }

    #[test]
    fn update_changes_the_selector_only_when_it_is_explicit() {
        assert_eq!(update_selector(Some("latest"), "0.22.8"), "latest");
    }

    #[test]
    fn update_without_a_version_resolves_the_selector_status_reports() {
        let compose = crate::ComposeFile::parse(
            "containers:
  tagged:
    worker: package://state
    version: next
  ranged:
    worker: package://queue
    version: ^0.22
  pinned:
    worker: package://cache
    version: 0.22.8
",
            Path::new("worker-compose.yaml"),
        )
        .unwrap();
        let asked = ["tagged", "ranged", "pinned"]
            .map(|key| crate::edit::parse_worker(key).unwrap())
            .to_vec();

        let (roots, unchanged) = update_roots(&compose, &asked).unwrap();

        assert!(!unchanged);
        let selectors = roots
            .iter()
            .map(|root| {
                let crate::edit::Source::Package { version, .. } = &root.source else {
                    unreachable!("update roots are packages");
                };
                (root.key.as_str(), version.as_deref())
            })
            .collect::<Vec<_>>();
        let reported = ["tagged", "ranged", "pinned"]
            .map(|key| (key, compose.containers[key].requested()))
            .to_vec();
        assert_eq!(selectors, reported);
        assert_eq!(
            reported,
            [
                ("tagged", Some("next")),
                ("ranged", Some("^0.22")),
                ("pinned", Some("0.22.8")),
            ]
        );
    }

    /// Runs one ignored fixture of this module alone in a subprocess, so the
    /// state directory it sets is its own.
    #[cfg(unix)]
    fn run_subprocess_fixture(name: &str) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                &format!("daemon::tests::{name}"),
                "--nocapture",
            ])
            .env_remove("III_COMPOSE_STATE_DIR")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the fixture did not run: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    /// `compose::update worker=state@latest` where `latest` is the release the
    /// lock already holds rewrites the file and the lock and restarts nothing.
    /// Status must report the new selector, not the one the held declaration
    /// was loaded with.
    #[cfg(unix)]
    #[test]
    fn a_selector_only_update_reaches_status_without_a_restart() {
        run_subprocess_fixture("selector_only_update_fixture");
    }

    /// The same update while a status call that read the file before the
    /// update wrote it is still opening the project. Skipped, that load would
    /// finish afterwards with the replaced selector, and status would report it
    /// until the next restart.
    #[cfg(unix)]
    #[test]
    fn a_selector_only_update_reaches_a_project_still_loading() {
        run_subprocess_fixture("selector_only_update_during_a_load_fixture");
    }

    /// A project declaring `state@0.22.8`, locked, and a registry whose
    /// `latest` for it is that same release. Sets this process's state
    /// directory: call it only from a subprocess fixture.
    #[cfg(unix)]
    async fn selector_only_update_project() -> (tempfile::TempDir, wiremock::MockServer, PathBuf) {
        use sha2::{Digest, Sha256};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

        let root = tempfile::tempdir().unwrap();
        // SAFETY: this fixture runs alone in its subprocess, before daemon tasks.
        unsafe { std::env::set_var("III_COMPOSE_STATE_DIR", root.path().join("state")) };

        let script = b"#!/bin/sh\nexec sleep 30\n";
        let mut archive = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(script.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive
            .append_data(&mut header, "worker", &script[..])
            .unwrap();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gzip, &archive.into_inner().unwrap()).unwrap();
        let archive = gzip.finish().unwrap();
        let digest = format!("{:x}", Sha256::digest(&archive));

        let server = MockServer::start().await;
        let url = format!("{}/artifact", server.uri());
        let artifacts = serde_json::json!({
            (crate::registry::host_target()): { "url": url, "sha256": digest },
        });
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
            .mount(&server)
            .await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "graph": [{
                    "name": "state",
                    "version": "0.22.8",
                    "type": "binary",
                    "binaries": artifacts,
                }],
                "edges": [],
            })))
            .mount(&server)
            .await;

        let path = root.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  state:\n    worker: package://state\n    version: 0.22.8\n",
        )
        .unwrap();
        let lock = serde_json::json!({
            "version": 1,
            "containers": {
                "state": {
                    "worker": "package://state",
                    "requested": "0.22.8",
                    "resolved": {
                        "name": "state",
                        "version": "0.22.8",
                        "type": "binary",
                        "artifacts": artifacts,
                    },
                },
            },
            "graphs": { "state": ["state"] },
        });
        std::fs::write(
            crate::lockfile::lock_path(&path),
            serde_yaml::to_string(&lock).unwrap(),
        )
        .unwrap();
        (root, server, path)
    }

    /// The selector and the locked version status reports for `state`.
    #[cfg(unix)]
    fn reported_state(
        status: Vec<crate::project::ContainerStatus>,
    ) -> (Option<String>, Option<String>) {
        status
            .into_iter()
            .find(|container| container.container == "state")
            .map(|container| (container.requested, container.version))
            .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "subprocess fixture: installs into a package cache of its own"]
    async fn selector_only_update_fixture() {
        let (_root, server, path) = selector_only_update_project().await;
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            "selector-update".to_string(),
            None,
            EnginePolicy::External,
        );
        let before = daemon.status(Some(&path)).await.unwrap();
        assert_eq!(
            reported_state(before.status().await.unwrap()),
            (Some("0.22.8".to_string()), Some("0.22.8".to_string()))
        );

        let outcome = crate::registry::TEST_REGISTRY
            .scope(
                server.uri(),
                daemon.update(
                    Some(&path),
                    &["state@latest".to_string()],
                    "selector-update".to_string(),
                ),
            )
            .await
            .unwrap();

        let outcome = serde_json::to_value(outcome).unwrap();
        assert_eq!(outcome["status"], "ok", "{outcome}");
        assert_eq!(outcome["changed"], true, "{outcome}");
        let written = crate::ComposeFile::load(&path).unwrap();
        assert_eq!(written.containers["state"].requested(), Some("latest"));
        let after = daemon.status(Some(&path)).await.unwrap();
        assert!(
            Arc::ptr_eq(&before, &after),
            "the update restarted the project, so this is not the no-restart path"
        );
        assert_eq!(
            reported_state(after.status().await.unwrap()),
            (Some("latest".to_string()), Some("0.22.8".to_string()))
        );
        daemon.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "subprocess fixture: installs into a package cache of its own"]
    async fn selector_only_update_during_a_load_fixture() {
        let (_root, server, path) = selector_only_update_project().await;
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            "selector-update-loading".to_string(),
            None,
            EnginePolicy::External,
        );

        // Stands in for `Daemon::project` behind a status call, held after it
        // read the file: the update finds this project still loading.
        let cell = Arc::clone(
            daemon
                .projects
                .lock()
                .await
                .entry(path.canonicalize().unwrap())
                .or_default(),
        );
        let (file_read, read) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let loading = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let path = path.clone();
            async move {
                cell.get_or_try_init(|| async move {
                    let mut compose = ComposeFile::load(&path)?;
                    crate::lockfile::attach(&mut compose)?;
                    file_read.send(()).unwrap();
                    held.await.unwrap();
                    Project::open_with_shutdown(
                        &daemon.daemon_namespace,
                        daemon.project_namespace(&compose),
                        compose,
                        Arc::clone(&daemon.engine),
                        daemon.engine_url.clone(),
                        daemon.shutdown.clone(),
                    )
                    .await
                })
                .await
                .cloned()
            }
        });
        read.await.unwrap();

        let update = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            let path = path.clone();
            crate::registry::TEST_REGISTRY.scope(server.uri(), async move {
                daemon
                    .update(
                        Some(&path),
                        &["state@latest".to_string()],
                        "selector-update".to_string(),
                    )
                    .await
            })
        });
        // The load finishes only once the update has written the file.
        tokio::time::timeout(Duration::from_secs(30), async {
            while crate::ComposeFile::load(&path)
                .ok()
                .and_then(|written| written.containers["state"].version.clone())
                .as_deref()
                != Some("latest")
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the update never wrote the file");
        release.send(()).unwrap();

        let loaded = loading.await.unwrap().unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), update)
            .await
            .expect("the update must not wait on anything but the load")
            .unwrap()
            .unwrap();
        let outcome = serde_json::to_value(outcome).unwrap();
        assert_eq!(outcome["status"], "ok", "{outcome}");
        assert_eq!(outcome["changed"], true, "{outcome}");
        let after = daemon.status(Some(&path)).await.unwrap();
        assert!(
            Arc::ptr_eq(&loaded, &after),
            "status must answer with the project the held load produced"
        );
        assert_eq!(
            reported_state(after.status().await.unwrap()),
            (Some("latest".to_string()), Some("0.22.8".to_string()))
        );
        daemon.shutdown().await;
    }

    #[test]
    fn expanded_graph_keeps_an_explicit_root_selector() {
        let mut asked = package("state");
        let crate::edit::Source::Package { version, .. } = &mut asked.source else {
            unreachable!();
        };
        *version = Some("next".to_string());
        let graph = crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: vec![crate::registry::Node {
                name: "state".to_string(),
                version: "0.22.8".to_string(),
                kind: "binary".to_string(),
                ..Default::default()
            }],
            edges: Vec::new(),
        };

        let expanded = expand_graph(&asked, "state", graph, &BTreeSet::new()).unwrap();

        assert_eq!(
            expanded[0].source,
            crate::edit::Source::Package {
                reference: "state".to_string(),
                version: Some("next".to_string()),
            }
        );
    }

    #[test]
    fn configurable_engine_root_points_to_engine_workers() {
        let graph = crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: vec![crate::registry::Node {
                name: "configuration".to_string(),
                version: "0.23.0".to_string(),
                kind: "engine".to_string(),
                ..Default::default()
            }],
            edges: Vec::new(),
        };

        let error = expand_graph(
            &package("configuration"),
            "configuration",
            graph,
            &BTreeSet::new(),
        )
        .expect_err("engine-owned roots must not become compose containers");
        assert_eq!(error.code(), "ENGINE_WORKER_IS_BUILTIN");
        let message = error.to_string();
        assert!(message.contains("supplied by the engine"), "{message}");
        assert!(
            message.contains("engine.workers.configuration"),
            "{message}"
        );
    }

    #[test]
    fn injected_engine_root_says_no_declaration_is_needed() {
        let graph = crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: vec![crate::registry::Node {
                name: "iii-engine-functions".to_string(),
                version: "0.23.0".to_string(),
                kind: "engine".to_string(),
                ..Default::default()
            }],
            edges: Vec::new(),
        };

        let error = expand_graph(
            &package("iii-engine-functions"),
            "iii-engine-functions",
            graph,
            &BTreeSet::new(),
        )
        .expect_err("injected engine roots must not become compose containers");
        let message = error.to_string();
        assert!(message.contains("injected automatically"), "{message}");
        assert!(message.contains("must not be declared"), "{message}");
    }

    #[test]
    fn engine_dependencies_are_filtered_from_expanded_graphs() {
        let graph = crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: vec![
                crate::registry::Node {
                    name: "api".to_string(),
                    version: "1.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
                crate::registry::Node {
                    name: "configuration".to_string(),
                    version: "0.23.0".to_string(),
                    kind: "engine".to_string(),
                    ..Default::default()
                },
                crate::registry::Node {
                    name: "state".to_string(),
                    version: "2.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
            ],
            edges: vec![
                ("api".to_string(), "configuration".to_string()),
                ("api".to_string(), "state".to_string()),
            ],
        };

        let expanded =
            expand_graph(&package("api"), "api", graph, &BTreeSet::new()).expect("expand graph");
        let names: Vec<&str> = expanded.iter().map(|entry| entry.key.as_str()).collect();
        assert_eq!(names, vec!["state", "api"]);
        assert_eq!(expanded[1].start_after, vec!["state"]);
    }

    #[test]
    fn expanded_graph_is_dependency_first_even_when_registry_nodes_are_not() {
        let graph = crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: vec![
                crate::registry::Node {
                    name: "state".to_string(),
                    version: "2.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
                crate::registry::Node {
                    name: "db".to_string(),
                    version: "3.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
                crate::registry::Node {
                    name: "api".to_string(),
                    version: "1.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
            ],
            edges: vec![
                ("api".to_string(), "state".to_string()),
                ("state".to_string(), "db".to_string()),
            ],
        };

        let expanded =
            expand_graph(&package("api"), "api", graph, &BTreeSet::new()).expect("expand graph");
        let names: Vec<&str> = expanded.iter().map(|entry| entry.key.as_str()).collect();
        assert_eq!(names, vec!["db", "state", "api"]);
    }

    #[test]
    fn expanded_graph_rejects_registry_dependency_cycles() {
        let graph = crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: vec![
                crate::registry::Node {
                    name: "api".to_string(),
                    version: "1.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
                crate::registry::Node {
                    name: "state".to_string(),
                    version: "2.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
            ],
            edges: vec![
                ("api".to_string(), "state".to_string()),
                ("state".to_string(), "api".to_string()),
            ],
        };

        let error = expand_graph(&package("api"), "api", graph, &BTreeSet::new())
            .expect_err("registry dependency cycles must be rejected");
        assert_eq!(error.code(), "DEPENDENCY_CYCLE");
    }

    #[test]
    fn local_path_worker_satisfies_a_registry_dependency() {
        let graph = crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: vec![
                crate::registry::Node {
                    name: "tailscale".to_string(),
                    version: "1.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
                crate::registry::Node {
                    name: "console".to_string(),
                    version: "1.9.11".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
            ],
            edges: vec![("tailscale".to_string(), "console".to_string())],
        };
        let path_workers = BTreeSet::from(["console".to_string()]);

        let expanded =
            expand_graph(&package("tailscale"), "tailscale", graph, &path_workers).unwrap();

        assert_eq!(
            expanded,
            vec![crate::edit::NewContainer {
                key: "tailscale".to_string(),
                source: crate::edit::Source::Package {
                    reference: "tailscale".to_string(),
                    version: Some("1.0.0".to_string()),
                },
                start_after: vec!["console".to_string()],
                fields: serde_yaml::Mapping::new(),
            }]
        );
    }

    #[test]
    fn local_path_worker_stops_registry_dependency_expansion() {
        let graph = crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: vec![
                crate::registry::Node {
                    name: "tailscale".to_string(),
                    version: "1.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
                crate::registry::Node {
                    name: "console".to_string(),
                    version: "1.9.11".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
                crate::registry::Node {
                    name: "state".to_string(),
                    version: "2.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
            ],
            edges: vec![
                ("tailscale".to_string(), "console".to_string()),
                ("console".to_string(), "state".to_string()),
            ],
        };
        let path_workers = BTreeSet::from(["console".to_string()]);

        let expanded =
            expand_graph(&package("tailscale"), "tailscale", graph, &path_workers).unwrap();

        assert_eq!(
            expanded,
            vec![crate::edit::NewContainer {
                key: "tailscale".to_string(),
                source: crate::edit::Source::Package {
                    reference: "tailscale".to_string(),
                    version: Some("1.0.0".to_string()),
                },
                start_after: vec!["console".to_string()],
                fields: serde_yaml::Mapping::new(),
            }]
        );
    }

    #[test]
    fn dependency_reachable_without_the_local_worker_is_still_declared() {
        let graph = crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: vec![
                crate::registry::Node {
                    name: "tailscale".to_string(),
                    version: "1.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
                crate::registry::Node {
                    name: "console".to_string(),
                    version: "1.9.11".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
                crate::registry::Node {
                    name: "state".to_string(),
                    version: "2.0.0".to_string(),
                    kind: "binary".to_string(),
                    ..Default::default()
                },
            ],
            edges: vec![
                ("tailscale".to_string(), "console".to_string()),
                ("tailscale".to_string(), "state".to_string()),
                ("console".to_string(), "state".to_string()),
            ],
        };
        let path_workers = BTreeSet::from(["console".to_string()]);

        let expanded =
            expand_graph(&package("tailscale"), "tailscale", graph, &path_workers).unwrap();
        let names: Vec<&str> = expanded.iter().map(|worker| worker.key.as_str()).collect();

        assert_eq!(names, vec!["state", "tailscale"]);
    }

    #[test]
    fn explicitly_requested_path_worker_is_still_a_source_conflict() {
        let graph = crate::registry::Graph {
            selections: BTreeMap::new(),
            root: None,
            nodes: vec![crate::registry::Node {
                name: "console".to_string(),
                version: "1.9.11".to_string(),
                kind: "binary".to_string(),
                ..Default::default()
            }],
            edges: Vec::new(),
        };
        let path_workers = BTreeSet::from(["console".to_string()]);
        let expanded = expand_graph(&package("console"), "console", graph, &path_workers).unwrap();
        let text = "containers:\n  console:\n    worker: path://../console\n";

        let error = crate::edit::upsert_container(text, &expanded[0]).unwrap_err();

        assert_eq!(error.code(), "WORKER_SOURCE_CHANGED");
    }

    #[tokio::test]
    async fn managed_daemon_uses_the_policy_engine_url() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "engine: { url: 'ws://127.0.0.1:2/ws', workers: {} }\ncontainers: {}\n",
        )
        .unwrap();
        let compose = ComposeFile::load(&path).unwrap();
        let policy = EnginePolicy::managed(&compose).unwrap();

        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            "managed-url-test".to_string(),
            None,
            policy,
        );

        assert_eq!(daemon.engine_url, "ws://127.0.0.1:2/ws");
    }

    /// A project whose `vm` container boots in a VM, beside its compose file.
    fn vm_project(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("vm")).unwrap();
        std::fs::write(
            dir.path().join("vm/iii.worker.yaml"),
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        )
        .unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(&path, text).unwrap();
        (dir, path)
    }

    /// A gzip tarball holding one file, `name`, with `mode`.
    fn archive_of(name: &str, mode: u32, body: &[u8]) -> Vec<u8> {
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        archive.append_data(&mut header, name, body).unwrap();
        archive.into_inner().unwrap().finish().unwrap()
    }

    /// A stand-in engine: `sandbox-libkrun` is registered while the last pid in
    /// `<root>/adapter.pids` lives, and any other worker while `<root>/<worker>/pid` does, with the
    /// `fx` in its `fx.json`.
    async fn pid_engine(root: &Path) -> String {
        use crate::sandbox::tests::{answered, fake_engine_url, not_found};
        let root = root.to_path_buf();
        let alive = |pid: Option<String>| {
            pid.and_then(|pid| pid.lines().last().and_then(|pid| pid.trim().parse().ok()))
                .is_some_and(crate::process::is_running)
        };
        let (url, _called) = fake_engine_url(move |function, asked| match function {
            "engine::workers::list" => {
                let mut workers = Vec::new();
                if alive(std::fs::read_to_string(root.join("adapter.pids")).ok()) {
                    workers.push("sandbox-libkrun".to_string());
                }
                for entry in std::fs::read_dir(&root).unwrap().flatten() {
                    if alive(std::fs::read_to_string(entry.path().join("pid")).ok()) {
                        workers.push(entry.file_name().to_string_lossy().into_owned());
                    }
                }
                let workers: Vec<_> = workers
                    .iter()
                    .map(|worker| serde_json::json!({ "name": worker, "namespace": "default" }))
                    .collect();
                answered(serde_json::json!({ "workers": workers }))
            }
            "engine::functions::list" => answered(serde_json::json!({ "functions": [] })),
            "engine::workers::info" => {
                let name = asked["name"].as_str().unwrap_or_default();
                let fx = std::fs::read_to_string(root.join(name).join("fx.json"));
                let fx = fx.ok().and_then(|fx| serde_json::from_str(&fx).ok());
                answered(serde_json::json!({
                    "worker": { "name": name, "namespace": "default",
                        "fx": fx.unwrap_or(serde_json::Value::Null) },
                    "functions": [], "observers": [],
                }))
            }
            "configuration::get" => {
                serde_json::json!({ "error": { "code": "NOT_FOUND", "message": "none" } })
            }
            "configuration::migration-capabilities" => {
                answered(serde_json::json!({ "source_priority_archive_revision": 1 }))
            }
            "configuration::migrate" => answered(serde_json::json!({ "action": "missing" })),
            _ => not_found(),
        })
        .await;
        url
    }

    /// A daemon on `engine`, once connected.
    async fn connected_daemon(name: &str, engine: String) -> Arc<Daemon> {
        let daemon = Daemon::start(
            engine,
            format!("{name}-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        while !daemon.engine().is_connected() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        daemon
    }

    /// Each version its own archive: an unchanged digest is an unchanged package.
    fn bundle(name: &str, version: &str) -> Vec<u8> {
        archive_of(
            crate::registry::BUNDLE_MANIFEST,
            0o644,
            format!("name: {name}\n# {version}\n").as_bytes(),
        )
    }

    /// Host bundles `keys`, each locked at 0.1.0 and running on a stand-in engine, with the
    /// registry that serves any version of them. The build of `<key>` fails while
    /// `<root>/fail-<key>` exists; while `<root>/slow` does, the first build passes and the next
    /// one hangs, touching `<root>/building`.
    #[cfg(unix)]
    async fn running_package_project(
        root: &Path,
        keys: &[&str],
    ) -> (wiremock::MockServer, PathBuf, Arc<Daemon>, Arc<Project>) {
        use sha2::{Digest, Sha256};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

        let server = MockServer::start().await;
        let uri = server.uri();
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .respond_with(move |request: &wiremock::Request| {
                let asked: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let name = asked["worker"].as_str().unwrap().to_string();
                let version = asked["version"]
                    .as_str()
                    .filter(|version| semver::Version::parse(version).is_ok())
                    .unwrap_or("0.2.0")
                    .to_string();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "graph": [{
                    "name": name, "version": version, "type": "bundle",
                    "author": { "handle": "acme" },
                    "archive_url": format!("{uri}/bundle/{name}/{version}"),
                    "sha256": hex::encode(Sha256::digest(bundle(&name, &version))),
                }]}))
            })
            .mount(&server)
            .await;
        let (mut containers, mut locked) = (String::new(), String::new());
        for key in keys {
            for version in ["0.1.0", "0.2.0"] {
                Mock::given(matchers::method("GET"))
                    .and(matchers::path(format!("/bundle/{key}/{version}")))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(bundle(key, version)))
                    .mount(&server)
                    .await;
            }
            std::fs::create_dir(root.join(key)).unwrap();
            containers.push_str(&format!(
                "  {key}:\n    worker: package://api.workers.iii.dev/{key}\n    version: \"0.1.0\"\n    scripts:\n      build: 'test ! -e {root}/fail-{key} && if test -e {root}/slow; then if test -e {root}/first; then touch {root}/building; sleep 30; else touch {root}/first; fi; fi'\n      run: grep '#' iii.worker.yaml > {root}/{key}/version; echo $$LABEL > {root}/{key}/label; printf %s \"$$III_FX\" > {root}/{key}/fx.json; echo $$$$ > {root}/{key}/pid; exec sleep 60\n",
                root = root.display()
            ));
            locked.push_str(&format!(
                "  {key}:\n    worker: package://api.workers.iii.dev/{key}\n    requested: 0.1.0\n    resolved:\n      name: {key}\n      version: 0.1.0\n      type: bundle\n      artifacts:\n        {}:\n          url: {}/bundle/{key}/0.1.0\n          sha256: \"{}\"\n",
                crate::registry::host_targets()[0],
                server.uri(),
                hex::encode(Sha256::digest(bundle(key, "0.1.0")))
            ));
        }
        let path = root.join("worker-compose.yaml");
        std::fs::write(
            &path,
            format!("startup_timeout: 60s\nstop_timeout: 100ms\ncontainers:\n{containers}"),
        )
        .unwrap();
        std::fs::write(
            crate::lockfile::lock_path(&path),
            format!("version: 1\ncontainers:\n{locked}"),
        )
        .unwrap();
        let daemon = connected_daemon("rebuild-package", pid_engine(root).await).await;
        let project = crate::registry::TEST_REGISTRY
            .scope(server.uri(), async {
                // As `compose::up` starts it: `.iii/workers/` is filled before the first build.
                let project = daemon
                    .prepare_start_project(&path, false, &daemon.shutdown.signal())
                    .await
                    .unwrap();
                let up = project.up(None, "first".into()).await;
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert!(
                    up.containers.iter().all(|one| one.error.is_none()),
                    "{up:?}"
                );
                project
            })
            .await;
        (server, path, daemon, project)
    }

    /// The pid container `key` runs as, once it runs.
    #[cfg(unix)]
    fn pid_of(root: &Path, key: &str) -> u32 {
        std::fs::read_to_string(root.join(key).join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// Spec 5.3 through `compose::add` and `compose::update`: a cancel during the rebuilds
    /// restarts nothing and answers `OPERATION_CANCELLED`, naming the container it already
    /// rebuilt; the retry restarts both, that one included: its package is current, but the add
    /// or update that rebuilt it did not restart it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_rebuild_restarts_nothing_and_a_retry_finishes_it() {
        for operation in ["add", "update"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            crate::state::TEST_PACKAGE_CACHE
                .scope(cache.path().to_path_buf(), async {
                    let (server, path, daemon, _project) =
                        running_package_project(&root, &["web", "job"]).await;
                    let call = |operation_id: String| {
                        let (daemon, path) = (Arc::clone(&daemon), path.clone());
                        let workers = vec!["web@0.2.0".to_string(), "job@0.2.0".to_string()];
                        crate::registry::TEST_REGISTRY.scope(server.uri(), async move {
                            match operation {
                                "add" => daemon.add(Some(&path), &workers, operation_id).await,
                                _ => daemon.update(Some(&path), &workers, operation_id).await,
                            }
                        })
                    };
                    let pids = || [pid_of(&root, "web"), pid_of(&root, "job")];
                    let before = pids();
                    std::fs::write(root.join("slow"), "").unwrap();
                    let cancelled = daemon.operations.create(1).await;
                    let building = root.join("building");

                    // The rebuild writes `building`, or the call ends before it does: bounded
                    // either way, and a call that ended first is reported.
                    let mutation = call(cancelled.id().to_string());
                    tokio::pin!(mutation);
                    let started = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                        tokio::select! {
                            outcome = &mut mutation => Some(outcome),
                            () = async {
                                while !building.exists() {
                                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                                }
                            } => None,
                        }
                    })
                    .await;
                    let outcome = match started {
                        Ok(None) => {
                            cancelled.cancel();
                            mutation.await
                        }
                        Ok(Some(outcome)) => {
                            panic!("{operation} ended before its rebuild started: {outcome:?}")
                        }
                        Err(_) => panic!("{operation}'s rebuild never started"),
                    };

                    let Err(error) = outcome else {
                        panic!("{operation} was not cancelled");
                    };
                    assert_eq!(error.code(), "OPERATION_CANCELLED", "{operation}: {error}");
                    let message = error.to_string();
                    assert!(
                        ["web", "job"].iter().any(|key| message.contains(&format!(
                            "rebuilt and not yet restarted: {key}. Retry the {operation}"
                        ))),
                        "{operation}: {message}"
                    );
                    assert_eq!(pids(), before, "{operation} restarted a container");
                    assert!(before.iter().all(|pid| crate::process::is_running(*pid)));

                    std::fs::remove_file(root.join("slow")).unwrap();
                    let finished =
                        serde_json::to_value(call("retry".into()).await.unwrap()).unwrap();

                    assert_eq!(finished["status"], "ok", "{operation}: {finished}");
                    let after = pids();
                    assert!(
                        after[0] != before[0] && after[1] != before[1],
                        "{operation}: {before:?} -> {after:?}"
                    );
                    daemon.shutdown().await;
                })
                .await;
        }
    }

    /// Spec 3.3 and 5.3: the restart after `compose::build` is the user's. An update that changes
    /// nothing afterwards restarts nothing, and answers that all is up to date.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_explicit_build_leaves_the_next_unchanged_update_restarting_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        Box::pin(
            crate::state::TEST_PACKAGE_CACHE.scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, project) =
                    running_package_project(&root, &["web"]).await;
                let before = pid_of(&root, "web");
                let record = root.join(".iii/build/web/build.json");
                let first = std::fs::metadata(&record).unwrap().modified().unwrap();
                let controller = crate::shutdown::ShutdownController::default();
                let run = Box::pin(project.build(Some("web"), "build", &controller.signal()))
                    .await
                    .unwrap();
                assert!(
                    !run.cancelled && run.results[0].status == crate::lifecycle::BuildStatus::Built,
                    "{:?}",
                    run.results
                );
                assert!(std::fs::metadata(&record).unwrap().modified().unwrap() > first);

                let (updated, lines) =
                    crate::report::capture_daemon_lines(crate::registry::TEST_REGISTRY.scope(
                        server.uri(),
                        Box::pin(daemon.update(
                            Some(&path),
                            &["web@0.1.0".to_string()],
                            "update".into(),
                        )),
                    ))
                    .await;

                let updated = serde_json::to_value(updated.unwrap()).unwrap();
                assert_eq!(updated["status"], "ok", "{updated}");
                assert_eq!(updated["changed"], false, "{updated}");
                assert_eq!(pid_of(&root, "web"), before, "the update restarted web");
                assert!(
                    !lines.iter().any(|line| line.contains("current build")),
                    "{lines:?}"
                );
                daemon.shutdown().await;
            }),
        )
        .await;
    }

    /// Spec 5.3 through `compose::add` and `compose::update`: the rebuild for the new package runs
    /// while the old build does; one that fails leaves it running, answers `BUILD_FAILED` saying
    /// how to finish, and a retry of the same call finishes it.
    #[cfg(unix)]
    #[tokio::test]
    async fn add_and_update_rebuild_before_restarting_and_a_retry_finishes() {
        for operation in ["add", "update"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            crate::state::TEST_PACKAGE_CACHE
                .scope(cache.path().to_path_buf(), async {
                    let (server, path, daemon, _project) =
                        running_package_project(&root, &["web"]).await;
                    let call = || {
                        let (daemon, path) = (Arc::clone(&daemon), path.clone());
                        let worker = vec!["web@0.2.0".to_string()];
                        crate::registry::TEST_REGISTRY.scope(server.uri(), async move {
                            let outcome = match operation {
                                "add" => daemon.add(Some(&path), &worker, "add".into()).await,
                                _ => daemon.update(Some(&path), &worker, "update".into()).await,
                            };
                            serde_json::to_value(outcome.unwrap()).unwrap()
                        })
                    };
                    let before = pid_of(&root, "web");
                    std::fs::write(root.join("fail-web"), "").unwrap();

                    let failed = call().await;

                    assert_eq!(failed["status"], "failed", "{operation}: {failed}");
                    assert_eq!(
                        failed["error"]["code"], "BUILD_FAILED",
                        "{operation}: {failed}"
                    );
                    let message = failed["error"]["message"].as_str().unwrap();
                    assert!(
                        message.contains("already name its new version")
                            && message.contains(&format!("retry the {operation}")),
                        "{operation}: {message}"
                    );
                    assert_eq!(pid_of(&root, "web"), before, "{operation} stopped web");
                    assert!(crate::process::is_running(before));
                    assert!(
                        std::fs::read_to_string(&path)
                            .unwrap()
                            .contains("version: \"0.2.0\"")
                    );

                    std::fs::remove_file(root.join("fail-web")).unwrap();
                    let finished = call().await;

                    assert_eq!(finished["status"], "ok", "{operation}: {finished}");
                    assert_eq!(finished["changed"], true, "{operation}: {finished}");
                    assert_ne!(
                        pid_of(&root, "web"),
                        before,
                        "{operation} did not restart web"
                    );
                    daemon.shutdown().await;
                })
                .await;
        }
    }

    /// Spec 5.3: a hand edit of a package `version` is rebuilt by `compose::up` while the
    /// worker still runs. A failed build leaves it running and fails the call; the next `up`
    /// rebuilds it and restarts it.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_rebuilds_an_edited_package_before_it_restarts_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, _project) =
                    running_package_project(&root, &["web"]).await;
                let up = || {
                    let (daemon, path) = (Arc::clone(&daemon), path.clone());
                    crate::registry::TEST_REGISTRY.scope(server.uri(), async move {
                        daemon.up(Some(&path), None, "up".into()).await.unwrap()
                    })
                };
                let before = pid_of(&root, "web");
                let text = std::fs::read_to_string(&path).unwrap();
                std::fs::write(
                    &path,
                    text.replace("version: \"0.1.0\"", "version: \"0.2.0\""),
                )
                .unwrap();
                std::fs::write(root.join("fail-web"), "").unwrap();

                let failed = up().await;

                assert_eq!(failed.status, OpStatus::Failed, "{failed:?}");
                let error = failed.primary_error.as_ref().expect("an error");
                assert_eq!(error.code, "BUILD_FAILED", "{failed:?}");
                assert!(error.message.contains("retry the up"), "{error:?}");
                assert_eq!(pid_of(&root, "web"), before, "the up stopped web");
                assert!(crate::process::is_running(before));

                std::fs::remove_file(root.join("fail-web")).unwrap();
                let finished = up().await;

                assert_eq!(finished.status, OpStatus::Ok, "{finished:?}");
                assert!(finished.changed, "{finished:?}");
                assert_ne!(pid_of(&root, "web"), before, "the up did not restart web");
                daemon.shutdown().await;
            })
            .await;
    }

    /// The `III_FX` that container `key` runs with.
    #[cfg(target_os = "linux")]
    fn fx_env_of(root: &Path, key: &str) -> String {
        let path = format!("/proc/{}/environ", pid_of(root, key));
        // Linux gives no bytes in the middle of an exec.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut environ = std::fs::read(&path).unwrap();
        while environ.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
            environ = std::fs::read(&path).unwrap();
        }
        assert!(!environ.is_empty(), "the environment stays empty");
        environ
            .split(|byte| *byte == 0)
            .find_map(|entry| entry.strip_prefix(b"III_FX="))
            .map(|value| String::from_utf8_lossy(value).into_owned())
            .expect("the worker has no III_FX")
    }

    #[cfg(target_os = "linux")]
    const TRUSTED: &str = r#"{"ceiling":"confirmed"}"#;
    #[cfg(target_os = "linux")]
    const UNTRUSTED: &str = r#"{"ceiling":"self-declared"}"#;

    /// `web` and `job` of the author `acme`, both running with the trust of `fx.trust.authors`.
    /// Returns the text of the file without that trust too.
    #[cfg(target_os = "linux")]
    async fn running_trusted_project(
        root: &Path,
    ) -> (
        wiremock::MockServer,
        PathBuf,
        Arc<Daemon>,
        Arc<Project>,
        String,
    ) {
        let (server, path, daemon, _) = running_package_project(root, &["web", "job"]).await;
        let text = std::fs::read_to_string(&path).unwrap();
        let lock = crate::lockfile::lock_path(&path);
        let locked = std::fs::read_to_string(&lock).unwrap();
        let author = "      type: bundle\n      author: acme\n";
        std::fs::write(&lock, locked.replace("      type: bundle\n", author)).unwrap();
        std::fs::write(&path, format!("{text}fx: {{trust: {{authors: [acme]}}}}\n")).unwrap();
        let done = daemon.restart(Some(&path), None, "restart".into());
        let done = crate::registry::TEST_REGISTRY
            .scope(server.uri(), done)
            .await;
        assert_eq!(done.as_ref().unwrap().status, OpStatus::Ok, "{done:?}");
        assert_eq!(fx_env_of(root, "web"), TRUSTED);
        assert_eq!(fx_env_of(root, "job"), TRUSTED);
        let project = daemon.project(&path).await.unwrap();
        (server, path, daemon, project, text)
    }

    /// iii fx: a restart of one worker applies an author that left `fx.trust.authors`. Another
    /// running worker of that author keeps its ceiling until its own restart or `compose::up`,
    /// and the restart names it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_restart_applies_a_trust_that_left_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, project, text) = running_trusted_project(&root).await;
                std::fs::write(&path, &text).unwrap();
                let registry = &crate::registry::TEST_REGISTRY;

                // A call that restarts nothing takes nothing of the file.
                let typo = daemon.restart(Some(&path), Some("typo"), "typo".into());
                let typo = registry.scope(server.uri(), typo).await;
                assert!(typo.is_err() || typo.as_ref().unwrap().status == OpStatus::Failed);
                let held = project.held_file().await;
                assert!(held.fx.trusted_authors.contains("acme"));

                let web = daemon.restart(Some(&path), Some("web"), "restart".into());
                let web = registry.scope(server.uri(), web);
                let (done, lines) = crate::report::capture_daemon_lines(web).await;
                assert_eq!(done.as_ref().unwrap().status, OpStatus::Ok, "{done:?}");
                assert_eq!(fx_env_of(&root, "web"), UNTRUSTED);
                assert_eq!(fx_env_of(&root, "job"), TRUSTED, "job restarted");
                let waits = |key: &str| {
                    let text = format!("container '{key}' still runs with the trust");
                    lines.iter().any(|line| line.contains(&text))
                };
                assert!(waits("job") && !waits("web"), "{lines:?}");

                let web = pid_of(&root, "web");
                let up = daemon.up(Some(&path), None, "up".to_string());
                let up = registry.scope(server.uri(), up).await;
                assert_eq!(up.as_ref().unwrap().status, OpStatus::Ok, "{up:?}");
                assert_eq!(fx_env_of(&root, "job"), UNTRUSTED);
                assert_eq!(pid_of(&root, "web"), web, "the up restarted web again");
                daemon.shutdown().await;
            })
            .await;
    }

    /// iii fx: `compose::add` of a worker that is there and stopped starts it with the trust of the
    /// file.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_add_starts_a_stopped_worker_with_the_trust_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, project, text) = running_trusted_project(&root).await;
                let web = ["web@0.1.0".to_string()];
                // The first add completes the lock, so the second one changes nothing.
                for (trust, ceiling) in [(true, TRUSTED), (false, UNTRUSTED)] {
                    let down = project.down(Some("web"), "down".into()).await;
                    assert_eq!(down.status, OpStatus::Ok, "{down:?}");
                    if !trust {
                        std::fs::write(&path, &text).unwrap();
                    }
                    let add = daemon.add(Some(&path), &web, "add".into());
                    let registry = &crate::registry::TEST_REGISTRY;
                    let added = registry.scope(server.uri(), add).await;
                    assert_eq!(added.as_ref().unwrap().status, OpStatus::Ok, "{added:?}");
                    assert_eq!(fx_env_of(&root, "web"), ceiling);
                }
                daemon.shutdown().await;
            })
            .await;
    }

    /// iii fx: whichever call read the file or the lock first, the next `compose::up` restarts a
    /// worker that still runs with a trust that is gone.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_up_restarts_each_worker_with_a_trust_that_is_gone() {
        for read_by in ["compose::remove", "an edit", "the lock"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            crate::state::TEST_PACKAGE_CACHE
                .scope(cache.path().to_path_buf(), async {
                    let (server, path, daemon, _, text) = running_trusted_project(&root).await;
                    let registry = &crate::registry::TEST_REGISTRY;
                    match read_by {
                        "compose::remove" => {
                            std::fs::write(&path, &text).unwrap();
                            let job = ["job".to_string()];
                            let remove = daemon.remove(Some(&path), &job, "rm".into(), false);
                            let done = registry.scope(server.uri(), remove).await;
                            assert_eq!(done.as_ref().unwrap().status, OpStatus::Ok, "{done:?}");
                        }
                        "an edit" => {
                            std::fs::write(&path, &text).unwrap();
                            let signal = daemon.cancellation("edit");
                            let declared = daemon.prepare_declared_project(
                                &path,
                                false,
                                Takes::Nothing,
                                &signal,
                            );
                            let (project, declared, _) =
                                registry.scope(server.uri(), declared).await.unwrap();
                            let edit = project.reconcile_file(declared, &[], "edit".into());
                            let (_, up, _) = registry.scope(server.uri(), edit).await;
                            assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                        }
                        _ => {
                            let lock = crate::lockfile::lock_path(&path);
                            let locked = std::fs::read_to_string(&lock).unwrap();
                            std::fs::write(&lock, locked.replace("author: acme", "author: other"))
                                .unwrap();
                        }
                    }
                    assert_eq!(fx_env_of(&root, "web"), TRUSTED, "{read_by}");

                    let up = daemon.up(Some(&path), None, "up".to_string());
                    let up = registry.scope(server.uri(), up).await;
                    assert_eq!(up.as_ref().unwrap().status, OpStatus::Ok, "{up:?}");
                    assert_eq!(fx_env_of(&root, "web"), UNTRUSTED, "{read_by}");
                    let web = pid_of(&root, "web");
                    let up = daemon.up(Some(&path), None, "again".to_string());
                    registry.scope(server.uri(), up).await.unwrap();
                    assert_eq!(pid_of(&root, "web"), web, "{read_by}: restarted twice");
                    daemon.shutdown().await;
                })
                .await;
        }
    }

    /// Spec 3.3: `compose::remove` takes the container's `.iii/build/` and `.iii/workers/` along.
    #[cfg(unix)]
    #[tokio::test]
    async fn remove_takes_the_build_and_package_directories_of_the_container() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("api")).unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  api: {worker: path://./api, scripts: {run: echo $$$$ > pid; exec sleep 60}}\n  web:\n    worker: package://api.workers.iii.dev/web\n    version: 1.0.0\n    scripts: {run: node .}\n",
        )
        .unwrap();
        std::fs::write(
            crate::lockfile::lock_path(&path),
            format!(
                "version: 1\ncontainers:\n  web:\n    worker: package://api.workers.iii.dev/web\n    requested: 1.0.0\n    resolved:\n      name: web\n      version: 1.0.0\n      type: bundle\n      artifacts:\n        {}:\n          url: https://example.test/web\n          sha256: \"{}\"\n",
                crate::registry::host_targets()[0],
                "0".repeat(64)
            ),
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join(".iii/workers/web")).unwrap();
        // As `materialize_project` records what it copied: only a recorded container is
        // Compose's to prune.
        std::fs::write(
            dir.path().join(".iii/workers/.packages.json"),
            r#"{"schema":1,"containers":{"web":{"name":"web","version":"1.0.0","sha256":"sha256:00"}}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join(".iii/workers/mine")).unwrap();
        std::fs::create_dir_all(dir.path().join(".iii/build/web")).unwrap();
        std::fs::write(dir.path().join(".iii/build/web/build.json"), "{}").unwrap();
        // The rest of the project's `.iii/`, which the remove leaves alone.
        std::fs::write(dir.path().join(".iii/project.ini"), "[project]\n").unwrap();
        std::fs::create_dir_all(dir.path().join(".iii/compose/other")).unwrap();
        std::fs::write(dir.path().join(".iii/compose/other/state.json"), "{}").unwrap();
        let daemon = connected_daemon("remove-directories", pid_engine(dir.path()).await).await;

        // `.iii/workers/` follows the lock once the rest of the project is up again.
        let removed = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            daemon.remove(Some(&path), &["web".to_string()], "remove".into(), false),
        )
        .await
        .expect("the remove did not finish")
        .unwrap();
        let removed = serde_json::to_value(removed).unwrap();
        assert_eq!(removed["status"], "ok", "{removed}");

        assert!(!dir.path().join(".iii/workers/web").exists());
        assert!(!dir.path().join(".iii/build/web").exists());
        assert!(
            dir.path().join(".iii/workers/mine").exists(),
            "an unrecorded directory went"
        );
        assert!(dir.path().join(".iii/project.ini").is_file());
        assert!(dir.path().join(".iii/compose/other/state.json").is_file());
        assert!(!std::fs::read_to_string(&path).unwrap().contains("web"));
        daemon.shutdown().await;
    }

    /// Spec 7.1: `compose::add` of a registry bundle writes `start_after` and both `scripts`,
    /// beside the generated adapter, and answers for the bundle it added.
    #[cfg(unix)]
    #[tokio::test]
    async fn add_writes_the_explicit_vm_mode_of_a_bundle() {
        use sha2::{Digest, Sha256};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

        let adapter = adapter_archive();
        let bundle = archive_of(
            crate::registry::BUNDLE_MANIFEST,
            0o644,
            b"name: onboarding\nscripts: {start: node .}\n",
        );
        let server = MockServer::start().await;
        let (adapter_sha, bundle_sha, uri) = (
            hex::encode(Sha256::digest(&adapter)),
            hex::encode(Sha256::digest(&bundle)),
            server.uri(),
        );
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .respond_with(move |request: &wiremock::Request| {
                let asked: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let name = asked["worker"].as_str().unwrap();
                let node = if name == "sandbox-libkrun" {
                    serde_json::json!({
                        "name": name, "version": "0.5.0", "type": "binary",
                        "binaries": { (crate::registry::host_targets()[0]): {
                            "sha256": adapter_sha, "url": format!("{uri}/adapter"),
                        }},
                    })
                } else {
                    serde_json::json!({
                        "name": name, "version": "0.2.0", "type": "bundle",
                        "archive_url": format!("{uri}/bundle"), "sha256": bundle_sha,
                    })
                };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "graph": [node] }))
            })
            .mount(&server)
            .await;
        for (route, body) in [("/adapter", adapter.clone()), ("/bundle", bundle.clone())] {
            Mock::given(matchers::method("GET"))
                .and(matchers::path(route))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
                .mount(&server)
                .await;
        }
        // Every container required: the stand-in adapter exits before it registers, so the
        // reconciliation stops there, and the bundle's build never runs.
        let (dir, path) = vm_project(
            "required_default: true\ncontainers:\n  api:\n    worker: path://./api\n    scripts: { run: exit 0 }\n",
        );
        std::fs::create_dir(dir.path().join("api")).unwrap();
        let daemon = connected_daemon("add-bundle", pid_engine(dir.path()).await).await;
        let cache = tempfile::tempdir().unwrap();

        let outcome = crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(
                    server.uri(),
                    daemon.add(Some(&path), &["onboarding".to_string()], "add".into()),
                ),
            )
            .await
            .unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(
                "  onboarding:\n    worker: package://api.workers.iii.dev/onboarding\n    version: \"0.2.0\"\n    start_after: [sandbox-libkrun]\n    scripts:\n      build: iii call sandbox::build worker=onboarding\n      run: iii call sandbox::start worker=onboarding\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "  # added by compose::add\n  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    version: \"0.5.0\"\n"
            ),
            "{text}"
        );
        let outcome = serde_json::to_value(&outcome).unwrap();
        assert_eq!(outcome["changed"], true, "{outcome}");
        assert_eq!(outcome["worker"], "onboarding", "{outcome}");
        assert_eq!(outcome["version"], "0.2.0", "{outcome}");
        daemon.shutdown().await;
    }

    /// A stand-in `iii` in `<root>/bin` for the scripts of the VM container `key`: its
    /// `sandbox::build` writes a finished build, and its `sandbox::start` runs until it is stopped.
    #[cfg(unix)]
    fn vm_scripts(root: &Path, key: &str) -> PathBuf {
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let script = "#!/bin/sh\nif [ \"$2\" = sandbox::build ]; then\nmkdir -p \"$III_BUILD_DIR\" && printf '{\"schema\":1,\"container\":\"CONTAINER\",\"source\":{\"kind\":\"path\",\"dir\":\"./CONTAINER\"},\"command\":\"iii call sandbox::build\",\"dependency_files\":{},\"image\":{\"file\":\"image.erofs\",\"build_id\":\"sha256:1\",\"base_image\":{\"declared\":null,\"reference\":\"python\",\"digest\":null},\"adapter\":{\"name\":\"sandbox-libkrun\",\"version\":\"0.5.0\"},\"contract\":{\"major\":1,\"minor\":3}},\"built_at\":\"2026-11-10T00:00:00Z\"}' > \"$III_BUILD_DIR/build.json\" && printf sha256:1 > \"$III_BUILD_DIR/image.id\"\nexit 0\nfi\necho \"$III_WORKER_NAME\" >> ../started\necho $$ > pid\nexec sleep 60\n";
        std::fs::write(bin.join("iii"), script.replace("CONTAINER", key)).unwrap();
        std::fs::set_permissions(
            bin.join("iii"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        bin
    }

    /// Spec 7.2: an `up` that moves a running generated adapter into ADAPTER_RANGE restarts it
    /// on the new release, and the container that runs its VM through it follows. `before` runs
    /// between the start on the old release and that `up`.
    // Writes an executable shell script, which needs Unix permissions.
    #[cfg(unix)]
    async fn moves_the_adapter_into_range(before: impl AsyncFnOnce(&Daemon, &Path)) {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let archive = archive_of(
            &format!("sandbox-libkrun{}", std::env::consts::EXE_SUFFIX),
            0o755,
            format!(
                "#!/bin/sh\necho $$ >> {}/adapter.pids\nexec sleep 60\n",
                root.display()
            )
            .as_bytes(),
        );
        let server = crate::sandbox::tests::adapter_registry(&archive).await;
        crate::sandbox::tests::manifest(
            &root,
            "app",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        let bin = vm_scripts(&root, "app");
        let path = root.join("worker-compose.yaml");
        std::fs::write(
            &path,
            format!(
                "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  app:\n    worker: path://./app\n    start_after: [sandbox-libkrun]\n    environment: {{PATH: '{}:/usr/bin:/bin'}}\n    scripts: {{build: iii call sandbox::build, run: iii call sandbox::start}}\n  # added by compose::add\n  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    version: \"0.3.1\"\n",
                bin.display()
            ),
        )
        .unwrap();
        std::fs::write(
            crate::lockfile::lock_path(&path),
            format!(
                "version: 1\ncontainers:\n  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    requested: 0.3.1\n    resolved:\n      name: sandbox-libkrun\n      version: 0.3.1\n      type: binary\n      artifacts:\n        {}:\n          url: {}/artifact\n          sha256: \"{}\"\n",
                crate::registry::host_targets()[0],
                server.uri(),
                hex::encode(Sha256::digest(&archive))
            ),
        )
        .unwrap();
        let daemon = connected_daemon("adapter-update", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        let pids = || {
            std::fs::read_to_string(root.join("adapter.pids"))
                .unwrap_or_default()
                .lines()
                .count()
        };
        let started = || {
            std::fs::read_to_string(root.join("started"))
                .unwrap_or_default()
                .lines()
                .count()
        };

        crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(server.uri(), async {
                    // Running on 0.3.1, as a 0.26 daemon left it.
                    let project = daemon.project(&path).await.unwrap();
                    let up = project.up(None, "first".into()).await;
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                    assert_eq!((pids(), started()), (1, 1));

                    before(&daemon, &path).await;
                    let up = daemon.up(Some(&path), None, "again".into()).await.unwrap();
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                }),
            )
            .await;

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("    version: \"0.5.0\"\n"), "{text}");
        assert_eq!(pids(), 2, "the adapter was not restarted");
        assert_eq!(started(), 2, "app did not follow its adapter");
        daemon.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn up_restarts_a_running_adapter_it_moved_into_range() {
        moves_the_adapter_into_range(async |_, _| {}).await;
    }

    /// An earlier call wrote the new release and was cancelled before it restarted the adapter.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_restarts_an_adapter_that_a_cancelled_call_moved_into_range() {
        moves_the_adapter_into_range(async |daemon, path| {
            let prepared = daemon
                .prepare_start_project_scoped(path, false, Takes::Edit(None))
                .await;
            assert_eq!(prepared.unwrap().1.as_deref(), Some("sandbox-libkrun"));
        })
        .await;
    }

    /// The release moved while nothing ran, and the adapter started on it since: the `up` finds
    /// nothing to restart.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_restarts_no_adapter_that_started_after_it_moved_into_range() {
        moves_the_adapter_into_range(async |daemon, path| {
            let down = daemon.down(Some(path), None, "down".into()).await.unwrap();
            assert_eq!(down.status, OpStatus::Ok, "{down:?}");
            let prepared = daemon
                .prepare_start_project_scoped(path, false, Takes::Edit(None))
                .await;
            let up = prepared.unwrap().0.0.up(None, "second".into()).await;
            assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        })
        .await;
    }

    /// The block of the old release is gone from the file: the `up` writes the new release.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_restarts_an_adapter_that_it_writes_again_on_another_release() {
        moves_the_adapter_into_range(async |_, path| {
            let text = std::fs::read_to_string(path).unwrap();
            let block = text.find("  # added by compose::add\n").unwrap();
            let without = text[..block].replace("    start_after: [sandbox-libkrun]\n", "");
            std::fs::write(path, without).unwrap();
        })
        .await;
    }

    /// A compose file of host workers on [`pid_engine`]: `(key, start_after, LABEL)` each. A
    /// worker writes its pid to `<root>/<key>/pid` and its `LABEL` to `<root>/<key>/label`.
    #[cfg(unix)]
    fn label_project(root: &Path, head: &str, workers: &[(&str, &str, &str)]) -> String {
        let mut text = format!("{head}startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n");
        for (key, start_after, label) in workers {
            std::fs::create_dir_all(root.join(key)).unwrap();
            text.push_str(&format!(
                "  {key}:\n    worker: path://./{key}\n    start_after: [{start_after}]\n    \
                 environment: {{LABEL: {label}}}\n    scripts:\n      run: echo $$LABEL > \
                 {root}/{key}/label; echo $$$$ > {root}/{key}/pid; exec sleep 60\n",
                root = root.display()
            ));
        }
        text
    }

    #[cfg(unix)]
    fn label_of(root: &Path, key: &str) -> String {
        std::fs::read_to_string(root.join(key).join("label"))
            .unwrap()
            .trim()
            .to_string()
    }

    /// `compose::up` reads the compose file again and applies an edit. Only
    /// the worker whose declaration changed restarts, with its new value; the others keep their
    /// process. A `compose::restart` of one worker still starts the declaration Compose holds,
    /// and an `up` of one container applies the whole edit too.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_restarts_only_the_worker_whose_declaration_changed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let write = |a: &str, b: &str| {
            std::fs::write(
                &path,
                label_project(&root, "", &[("a", "", a), ("b", "a", b)]),
            )
            .unwrap();
        };
        write("v1", "v1");
        let daemon = connected_daemon("up-applies-edit", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let (a, b) = (pid_of(&root, "a"), pid_of(&root, "b"));
                assert_eq!(label_of(&root, "a"), "v1");

                write("v2", "v1");
                let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert!(up.changed, "{up:?}");
                assert_ne!(pid_of(&root, "a"), a, "a did not restart");
                assert_eq!(label_of(&root, "a"), "v2");
                assert!(!crate::process::is_running(a), "the old a still runs");
                assert_eq!(pid_of(&root, "b"), b, "b restarted");
                assert!(crate::process::is_running(b));
                let a = pid_of(&root, "a");

                // Compose now holds the edited file: the same file again changes nothing.
                let up = daemon.up(Some(&path), None, "again".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert!(!up.changed, "{up:?}");
                assert_eq!((pid_of(&root, "a"), pid_of(&root, "b")), (a, b));

                // A restart of one worker starts the declaration Compose holds, as before.
                write("v3", "v1");
                let restarted = daemon
                    .restart(Some(&path), Some("a"), "restart-a".into())
                    .await
                    .unwrap();
                assert!(!restarted.is_failed(), "{restarted:?}");
                assert_ne!(pid_of(&root, "a"), a, "a did not restart");
                assert_eq!(label_of(&root, "a"), "v2", "a restart applied the edit");
                let a = pid_of(&root, "a");

                // An `up` of one container restarts only what it starts: `b` depends on `a`, so
                // it keeps its previous declaration until an `up` that starts it.
                write("v3", "v2");
                let up = daemon
                    .up(Some(&path), Some("a"), "up-a".into())
                    .await
                    .unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert_ne!(pid_of(&root, "a"), a, "a did not restart");
                assert_eq!(label_of(&root, "a"), "v3");
                assert_eq!(pid_of(&root, "b"), b, "b restarted");
                assert_eq!(label_of(&root, "b"), "v1");
                let a = pid_of(&root, "a");

                let up = daemon.up(Some(&path), None, "up-all".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert_eq!(pid_of(&root, "a"), a, "a restarted again");
                assert_ne!(pid_of(&root, "b"), b, "b did not restart");
                assert_eq!(label_of(&root, "b"), "v2");
            })
            .await;
        daemon.shutdown().await;
    }

    /// A `compose::add` of the new worker `n`, or a `compose::remove` of `y`.
    #[cfg(unix)]
    async fn change_another(daemon: &Daemon, path: &Path, by: &str) -> MutationOutcome {
        let outcome = if by == "remove" {
            let removed = ["y".to_string()];
            daemon.remove(Some(path), &removed, by.into(), false).await
        } else {
            let root = path.parent().unwrap();
            std::fs::create_dir_all(root.join("n")).unwrap();
            let run = format!("echo $$$$ > {}/n/pid; exec sleep 60", root.display());
            let new = serde_json::json!({ "worker": "path://./n", "scripts": { "run": run } });
            let new = crate::edit::WorkerInput::Definition(new.as_object().unwrap().clone());
            daemon.add_configured(Some(path), &[new], by.into()).await
        };
        let outcome = outcome.unwrap();
        assert!(!outcome.is_failed(), "{by}: {outcome:?}");
        outcome
    }

    /// Edits the text of the compose file, as a person does.
    #[cfg(unix)]
    fn edit_text(path: &Path, from: &str, to: &str) {
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains(from), "no {from} in {text}");
        std::fs::write(path, text.replace(from, to)).unwrap();
    }

    /// An edit of `a`, then a `compose::add` or a `compose::remove` of another worker: that call
    /// leaves `a` alone, and the next `compose::up` applies the edit, once. `b` did not change: the
    /// edge to `y` that the remove took is no edit.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_applies_an_edit_made_before_an_add_or_a_remove() {
        for by in ["add", "remove"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let path = root.join("worker-compose.yaml");
            let workers = [("a", "y", "a1"), ("b", "y", "b1"), ("y", "", "y1")];
            std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
            let daemon = connected_daemon("up-edit-before", pid_engine(&root).await).await;
            let cache = tempfile::tempdir().unwrap();
            crate::state::TEST_PACKAGE_CACHE
                .scope(cache.path().to_path_buf(), async {
                    let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                    let (a, b) = (pid_of(&root, "a"), pid_of(&root, "b"));

                    edit_text(&path, "LABEL: a1", "LABEL: a2");
                    change_another(&daemon, &path, by).await;
                    let pids = (pid_of(&root, "a"), pid_of(&root, "b"));
                    assert_eq!(pids, (a, b), "{by} restarted another worker");

                    let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                    assert_eq!(label_of(&root, "a"), "a2", "{by} lost the edit: {up:?}");
                    assert!(!crate::process::is_running(a), "the old a still runs");
                    assert_eq!(pid_of(&root, "b"), b, "{by}: b restarted");

                    let up = daemon.up(Some(&path), None, "again".into()).await.unwrap();
                    assert!(!up.changed, "{by}: {up:?}");
                })
                .await;
            daemon.shutdown().await;
        }
    }

    /// `x` and the stopped `z` left the file and `w` is new in it, all by hand, before a
    /// `compose::add` and a `compose::remove` of other workers. Those start `w` and leave `x` and
    /// `z` as they are, and the next `compose::up` removes both.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_removes_a_worker_that_left_the_file_before_an_add_and_a_remove() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let workers = [
            ("x", "y", "x1"),
            ("z", "", "z1"),
            ("b", "", "b1"),
            ("y", "", "y1"),
        ];
        std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
        let daemon = connected_daemon("up-removed-before", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let (x, b) = (pid_of(&root, "x"), pid_of(&root, "b"));
                let down = daemon.down(Some(&path), Some("z"), "down".into()).await;
                assert_eq!(down.unwrap().status, OpStatus::Ok);

                let workers = [("w", "", "w1"), ("b", "", "b1"), ("y", "", "y1")];
                std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
                for by in ["add", "remove"] {
                    change_another(&daemon, &path, by).await;
                    assert!(crate::process::is_running(x), "{by} stopped x");
                    assert_eq!(pid_of(&root, "x"), x, "{by} restarted x");
                    let z = pid_of(&root, "z");
                    assert!(!crate::process::is_running(z), "{by} started z");
                }
                let w = pid_of(&root, "w");
                assert!(crate::process::is_running(w), "w did not start");

                let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert!(!crate::process::is_running(x), "x still runs: {up:?}");
                assert_eq!((pid_of(&root, "w"), pid_of(&root, "b")), (w, b));
                let project = daemon.loaded_project(&path).await.unwrap();
                let status = project.status().await.unwrap();
                let mut listed: Vec<_> = status.iter().map(|status| &status.container).collect();
                listed.sort();
                assert_eq!(listed, ["b", "n", "w"]);
            })
            .await;
        daemon.shutdown().await;
    }

    /// Several edits of `a` with calls between them, one of which fails: the last text applies. The
    /// text that `a` had at the start of a series is an edit as the others.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_applies_the_last_of_several_edits_with_calls_between_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let workers = [("a", "", "a1"), ("y", "", "y1")];
        std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
        let daemon = connected_daemon("up-last-edit", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");

                edit_text(&path, "LABEL: a1", "LABEL: a2");
                std::fs::create_dir_all(root.join("n")).unwrap();
                let bad = serde_json::json!({ "worker": "path://./n", "required": true,
                    "restart": "no", "scripts": { "run": "exit 3" } });
                let bad = crate::edit::WorkerInput::Definition(bad.as_object().unwrap().clone());
                let failed = daemon
                    .add_configured(Some(&path), &[bad], "bad".into())
                    .await;
                assert!(failed.as_ref().unwrap().is_failed(), "{failed:?}");
                edit_text(&path, "LABEL: a2", "LABEL: a3");
                change_another(&daemon, &path, "add").await;
                assert_eq!(label_of(&root, "a"), "a1");
                let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert_eq!(label_of(&root, "a"), "a3", "{up:?}");

                edit_text(&path, "LABEL: a3", "LABEL: a4");
                change_another(&daemon, &path, "remove").await;
                edit_text(&path, "LABEL: a4", "LABEL: a3");
                let up = daemon.up(Some(&path), None, "back".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert_eq!(label_of(&root, "a"), "a3", "{up:?}");
                assert!(crate::process::is_running(pid_of(&root, "a")));
                let up = daemon.up(Some(&path), None, "again".into()).await.unwrap();
                assert!(!up.changed, "{up:?}");
            })
            .await;
        daemon.shutdown().await;
    }

    /// An edit of a value that every worker takes from the file, before a `compose::add`: the next
    /// `compose::up` restarts them, but not the added worker, which started with that value.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_applies_an_edit_of_the_defaults_made_before_an_add() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let workers = [("a", "", "a1"), ("b", "", "b1")];
        std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
        let daemon = connected_daemon("up-defaults", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let old = [pid_of(&root, "a"), pid_of(&root, "b")];
                let defaults = "restart_default: always\nfx: {stale: ignore}\ncontainers:\n";
                edit_text(&path, "containers:\n", defaults);
                change_another(&daemon, &path, "add").await;
                assert_eq!(old.map(crate::process::is_running), [true, true]);
                let n = pid_of(&root, "n");
                let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert_eq!(old.map(crate::process::is_running), [false, false]);
                assert_eq!(pid_of(&root, "n"), n, "n restarted");
            })
            .await;
        daemon.shutdown().await;
    }

    /// A worker edited before a `compose::add` ends, and its policy starts it again from the
    /// declaration that it ran: the next `compose::up` applies the edit, once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_policy_leaves_an_edit_made_before_an_add_to_the_next_up() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let text = label_project(&root, "restart_default: always\n", &[("a", "", "a1")]);
        std::fs::write(&path, text).unwrap();
        let daemon = connected_daemon("up-policy", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let old = pid_of(&root, "a");
                edit_text(&path, "LABEL: a1", "LABEL: a2");
                change_another(&daemon, &path, "add").await;
                let project = daemon.loaded_project(&path).await.unwrap();
                nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(old as i32),
                    nix::sys::signal::Signal::SIGKILL,
                )
                .unwrap();
                while crate::process::is_running(old) {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                project.reap_unexpected_exits().await;
                while pid_of(&root, "a") == old || !project.is_running("a").await {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                assert_eq!(label_of(&root, "a"), "a1");
                let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert_eq!(label_of(&root, "a"), "a2", "{up:?}");
                let up = daemon.up(Some(&path), None, "again".into()).await.unwrap();
                assert!(!up.changed, "{up:?}");
            })
            .await;
        daemon.shutdown().await;
    }

    /// `web` runs 0.1.0 of `latest`, and an edit by hand locks 0.2.0 for it. A call that restarts
    /// or adds another worker leaves that to the next `compose::up`, also for the policy of `web`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_policy_leaves_an_edit_of_the_lock_to_the_next_up() {
        for operation in ["restart job", "add n"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            let calls = async {
                let (server, path, daemon, _) =
                    running_package_project(&root, &["web", "job"]).await;
                let calls = async {
                    let lock_path = crate::lockfile::lock_path(&path);
                    // The lock of `web` for `latest`, with what `version` resolves to.
                    let locked = async |version: &str| {
                        let update = operate(&daemon, &path, "update web", version).await;
                        assert_eq!(update.unwrap()["status"], "ok", "{version}");
                        let lock = std::fs::read_to_string(&lock_path).unwrap();
                        let (head, web) = lock.split_at(lock.find("  web:\n").unwrap());
                        let asked = format!("requested: {version}");
                        assert!(web.contains(&asked), "{web}");
                        format!("{head}{}", web.replacen(&asked, "requested: latest", 1))
                    };
                    let new = locked("0.2.0").await;
                    let old = locked("0.1.0").await;
                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::write(&path, text.replacen("\"0.1.0\"", "latest", 1)).unwrap();
                    std::fs::write(&lock_path, old).unwrap();
                    let up = operate(&daemon, &path, "up", "latest").await.unwrap();
                    assert_eq!(up["status"], "ok", "{up}");

                    std::fs::write(&lock_path, new).unwrap();
                    let other = operate(&daemon, &path, operation, "latest").await.unwrap();
                    assert_eq!(other["status"], "ok", "{operation}: {other}");
                    let project = daemon.loaded_project(&path).await.unwrap();
                    let again = project.restart_one("web", "policy".into()).await;
                    assert_eq!(again.status, OpStatus::Ok, "{operation}: {again:?}");
                    assert_eq!(ran(&root).0, "0.1.0", "{operation}");
                    let up = operate(&daemon, &path, "up", "latest").await.unwrap();
                    assert_eq!(up["status"], "ok", "{operation}: {up}");
                    assert_eq!(ran(&root).0, "0.2.0", "{operation}");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            };
            let cache = cache.path().to_path_buf();
            Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
        }
    }

    /// `.packages.json` cannot be read any more. The policy starts `web` again all the same, and no
    /// later call touches the files of `job`, which runs, until it restarts `job`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_lost_package_record_stops_no_start_and_changes_no_running_worker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        let calls = async {
            let (server, path, daemon, project) =
                running_package_project(&root, &["web", "job"]).await;
            let calls = async {
                let (web, job) = (pid_of(&root, "web"), pid_of(&root, "job"));
                let built = root.join(".iii/workers/job/built");
                std::fs::write(&built, "").unwrap();
                std::fs::write(root.join(".iii/workers/.packages.json"), "{").unwrap();

                let again = project.restart_one("web", "policy".into()).await;
                assert_eq!(again.status, OpStatus::Ok, "{again:?}");
                assert_ne!(pid_of(&root, "web"), web);
                for operation in ["add n", "up", "restart web", "update web"] {
                    let done = operate(&daemon, &path, operation, "0.1.0").await.unwrap();
                    assert_eq!(done["status"], "ok", "{operation}: {done}");
                    assert!(built.exists(), "{operation} replaced the files of job");
                    assert_eq!(pid_of(&root, "job"), job, "{operation}");
                }
                let done = operate(&daemon, &path, "restart job", "0.1.0").await;
                assert_eq!(done.unwrap()["status"], "ok");
                let packages = crate::registry::read_project_packages(&root).unwrap();
                let packages = packages.unwrap().containers;
                assert!(["web", "job"].iter().all(|key| packages.contains_key(*key)));
            };
            crate::registry::TEST_REGISTRY
                .scope(server.uri(), calls)
                .await;
            daemon.shutdown().await;
        };
        let cache = cache.path().to_path_buf();
        Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
    }

    /// An update of `web` fails in its build, and a person puts the file and the lock back. `web`
    /// still runs that version: an `up` restarts nothing, and brings its files back to it.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_up_after_an_update_taken_back_puts_the_package_files_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        let calls = async {
            let (server, path, daemon, _) = running_package_project(&root, &["web"]).await;
            let calls = async {
                let web = pid_of(&root, "web");
                let files = [path.clone(), crate::lockfile::lock_path(&path)];
                let before = files.clone().map(|file| std::fs::read(file).unwrap());
                std::fs::write(root.join("fail-web"), "").unwrap();
                let failed = operate(&daemon, &path, "update web", "0.2.0")
                    .await
                    .unwrap();
                assert_eq!(failed["status"], "failed", "{failed}");
                std::fs::remove_file(root.join("fail-web")).unwrap();
                for (file, text) in files.iter().zip(before) {
                    std::fs::write(file, text).unwrap();
                }

                let up = operate(&daemon, &path, "up", "0.1.0").await.unwrap();
                assert_eq!(up["status"], "ok", "{up}");
                assert_eq!(pid_of(&root, "web"), web);
                let packages = crate::registry::read_project_packages(&root).unwrap();
                assert_eq!(packages.unwrap().containers["web"].version, "0.1.0");
                let manifest = root.join(".iii/workers/web/iii.worker.yaml");
                let manifest = std::fs::read_to_string(manifest).unwrap();
                assert!(manifest.contains("# 0.1.0"), "{manifest}");
            };
            crate::registry::TEST_REGISTRY
                .scope(server.uri(), calls)
                .await;
            daemon.shutdown().await;
        };
        let cache = cache.path().to_path_buf();
        Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
    }

    /// The `scripts` of the bundle `web` leave the file, or its `build` gets one for a VM beside a
    /// `run` on the host. An update to the version that runs cannot start `web` from either, says
    /// so, and leaves `web` running.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_update_to_the_same_version_stops_no_worker_that_it_cannot_start() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        let calls = async {
            let (server, path, daemon, _) = running_package_project(&root, &["web"]).await;
            let calls = async {
                let web = pid_of(&root, "web");
                let text = std::fs::read_to_string(&path).unwrap();
                let scripts = &text[..text.find("    scripts:").unwrap()];
                let mixed =
                    "    scripts:\n      build: iii call sandbox::build\n      run: sleep 60\n";
                for (edited, code) in [
                    (scripts.to_string(), "VM_SCRIPTS_MISSING"),
                    (format!("{scripts}{mixed}"), "SANDBOX_BUILD_WITHOUT_RUN"),
                ] {
                    std::fs::write(&path, edited).unwrap();
                    let answer = operate(&daemon, &path, "update web", "0.1.0").await;
                    assert!(
                        crate::process::is_running(web),
                        "{code}: the update stopped web"
                    );
                    assert_eq!(answer.unwrap_err().code(), code);
                }
            };
            crate::registry::TEST_REGISTRY
                .scope(server.uri(), calls)
                .await;
            daemon.shutdown().await;
        };
        let cache = cache.path().to_path_buf();
        Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
    }

    /// An update of `web` takes its dependency `y` out of the file, and its rebuild fails. The
    /// retry ends `y` too, but not `job`, which a person took out meanwhile. With `back`, a person
    /// also put `y` back and took it out again: then `y` waits for the next `compose::up` as well.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_retried_update_ends_the_dependency_that_it_took_out() {
        for back in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            let calls = async {
                let (server, path, daemon, _) =
                    running_package_project(&root, &["web", "job", "y"]).await;
                let calls = async {
                    let lock_path = crate::lockfile::lock_path(&path);
                    let lock = std::fs::read_to_string(&lock_path).unwrap();
                    std::fs::write(
                        &lock_path,
                        format!("{lock}graphs:\n  web:\n  - web\n  - y\n"),
                    )
                    .unwrap();
                    edit_text(&path, "  y:\n", "  # added by compose::add\n  y:\n");
                    let runs = |key: &str| crate::process::is_running(pid_of(&root, key));
                    // The entry of the last worker in the file, taken out by hand.
                    let take_out = |key: &str| {
                        let text = std::fs::read_to_string(&path).unwrap();
                        let entry = text.find(&format!("  {key}:\n")).unwrap();
                        std::fs::write(&path, &text[..entry]).unwrap();
                        text[entry..].to_string()
                    };
                    let y = std::fs::read_to_string(&path).unwrap();
                    let y = y[y.find("  y:\n").unwrap()..].to_string();

                    std::fs::write(root.join("fail-web"), "").unwrap();
                    let failed = operate(&daemon, &path, "update web", "0.2.0")
                        .await
                        .unwrap();
                    assert_eq!(failed["status"], "failed", "{failed}");
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(!text.contains("  y:\n") && runs("y"), "{text}");
                    // `web` runs its old build, which needs `y`: a call for `job` ends neither.
                    let web = pid_of(&root, "web");
                    for operation in ["update job", "add job"] {
                        let label = operation.replace(' ', "-");
                        let edited = format!("{text}    environment: {{LABEL: {label}}}\n");
                        std::fs::write(&path, edited).unwrap();
                        let done = operate(&daemon, &path, operation, "0.1.0").await.unwrap();
                        assert_eq!(done["status"], "ok", "{operation}: {done}");
                        assert_eq!(label_of(&root, "job"), label);
                        assert!(runs("y"), "{operation} ended y: {done}");
                        assert_eq!(pid_of(&root, "web"), web, "{operation}");
                    }
                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::remove_file(root.join("fail-web")).unwrap();

                    if back {
                        std::fs::write(&path, format!("{text}{y}")).unwrap();
                        let up = operate(&daemon, &path, "up job", "0.2.0").await.unwrap();
                        assert_eq!(up["status"], "ok", "{up}");
                        take_out("y");
                    }
                    take_out("job");
                    let retry = operate(&daemon, &path, "update web", "0.2.0")
                        .await
                        .unwrap();
                    assert_eq!(retry["status"], "ok", "{retry}");
                    assert_eq!(ran(&root).0, "0.2.0");
                    assert_eq!((runs("y"), runs("job")), (back, true), "{retry}");
                    assert_eq!(root.join(".iii/workers/y").exists(), back);
                    let up = operate(&daemon, &path, "up", "0.2.0").await.unwrap();
                    assert_eq!(up["status"], "ok", "{up}");
                    assert_eq!((runs("y"), runs("job"), runs("web")), (false, false, true));
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            };
            let cache = cache.path().to_path_buf();
            Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
        }
    }

    /// An edit by hand that no start accepts: each call that restarts workers refuses the file
    /// while they still run, and before it writes anything.
    #[cfg(unix)]
    #[tokio::test]
    async fn no_call_stops_a_worker_for_a_file_that_cannot_start() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        let calls = async {
            let (server, path, daemon, _) = running_package_project(&root, &["web", "job"]).await;
            let calls = async {
                let lock_path = crate::lockfile::lock_path(&path);
                let pids = ["web", "job"].map(|key| pid_of(&root, key));
                let text = std::fs::read_to_string(&path).unwrap();
                let lock = std::fs::read(&lock_path).unwrap();
                let job = text.find("  job:\n").unwrap();
                let scripts = job + text[job..].find("    scripts:").unwrap();
                let mixed =
                    "    scripts:\n      build: iii call sandbox::build\n      run: sleep 60\n";
                let mixed = format!("{}{mixed}", &text[..scripts]);
                let gone = |key: &str| {
                    let entry = format!("  {key}:\n");
                    text.replace(&entry, &format!("{entry}    env_file: [./gone.env]\n"))
                };
                let newer = text[job..].replace("0.1.0", "9.9.9");
                let newer = format!("{}{newer}", &text[..job]);
                for (operation, version, edited, code) in [
                    ("restart", "", &mixed, "SANDBOX_BUILD_WITHOUT_RUN"),
                    ("restart", "", &gone("job"), "MISSING_ENV_FILE"),
                    ("restart", "", &newer, "PACKAGE_DOWNLOAD_FAILED"),
                    ("update web", "0.2.0", &mixed, "SANDBOX_BUILD_WITHOUT_RUN"),
                    ("update web", "0.2.0", &gone("job"), "MISSING_ENV_FILE"),
                    ("update web", "0.1.0", &gone("web"), "MISSING_ENV_FILE"),
                    ("add web", "0.2.0", &gone("web"), "MISSING_ENV_FILE"),
                    ("add web", "0.1.0", &gone("web"), "MISSING_ENV_FILE"),
                ] {
                    let call = format!("{operation} {version}, {code}");
                    std::fs::write(&path, edited).unwrap();
                    let answer = operate(&daemon, &path, operation, version).await;
                    assert!(
                        pids.iter().all(|pid| crate::process::is_running(*pid)),
                        "{call}"
                    );
                    assert_eq!(answer.expect_err(&call).code(), code, "{call}");
                    assert_eq!(&std::fs::read_to_string(&path).unwrap(), edited, "{call}");
                    assert_eq!(std::fs::read(&lock_path).unwrap(), lock, "{call}");
                    let packages = crate::registry::read_project_packages(&root).unwrap();
                    assert_eq!(
                        packages.unwrap().containers["web"].version,
                        "0.1.0",
                        "{call}"
                    );
                }

                // `restart web` starts the declaration that ran, which a later edit can break too.
                let named = |name: &str| gone("web").replace("gone", name);
                std::fs::write(root.join("one.env"), "").unwrap();
                std::fs::write(&path, named("one")).unwrap();
                let up = operate(&daemon, &path, "up", "").await.unwrap();
                assert_eq!(up["status"], "ok", "{up}");
                let web = pid_of(&root, "web");
                std::fs::rename(root.join("one.env"), root.join("two.env")).unwrap();
                std::fs::write(&path, named("two")).unwrap();
                let answer = operate(&daemon, &path, "restart web", "").await;
                assert!(crate::process::is_running(web), "restart web stopped it");
                assert_eq!(answer.unwrap_err().code(), "MISSING_ENV_FILE");
                for operation in ["up", "restart"] {
                    let done = operate(&daemon, &path, operation, "").await.unwrap();
                    assert_eq!(done["status"], "ok", "{operation}: {done}");
                }
                assert!(!crate::process::is_running(web));
            };
            crate::registry::TEST_REGISTRY
                .scope(server.uri(), calls)
                .await;
            daemon.shutdown().await;
        };
        let cache = cache.path().to_path_buf();
        Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
    }

    /// `--no-vm`: a worker gets the `env` of its manifest, without the names that only Compose
    /// sets. One that cannot be read is told while the worker still runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn without_vms_no_call_stops_a_worker_for_an_env_that_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let manifest = |env: &str| {
            let start = "env > env.txt; echo $$ > pid; exec sleep 60";
            let text = format!(
                "runtime: {{base_image: python}}\nenv: {env}\nscripts: {{start: '{start}'}}\n"
            );
            crate::sandbox::tests::manifest(&root, "web", &text);
        };
        let names = crate::spawn::RESERVED_ENV.iter().chain(&["MINE"]);
        let names: Vec<_> = names.map(|name| format!("{name}: forged")).collect();
        manifest(&format!("{{{}}}", names.join(", ")));
        let path = root.join("worker-compose.yaml");
        std::fs::write(
            &path,
            "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  web:\n    worker: path://./web\n    scripts: {build: iii call sandbox::build, run: iii call sandbox::start}\n",
        )
        .unwrap();
        let cache = tempfile::tempdir().unwrap();
        let calls = async {
            let daemon = connected_daemon("no-vm-env", pid_engine(&root).await).await;
            let up = operate(&daemon, &path, "up", "").await.unwrap();
            assert_eq!(up["status"], "ok", "{up}");
            let env = std::fs::read_to_string(root.join("web/env.txt")).unwrap();
            let forged: Vec<_> = env.lines().filter(|line| line.contains("forged")).collect();
            assert_eq!(forged, ["MINE=forged"]);

            let web = pid_of(&root, "web");
            manifest("{MINE: [1]}");
            for operation in ["restart web", "restart", "up"] {
                let answer = operate(&daemon, &path, operation, "").await;
                assert!(crate::process::is_running(web), "{operation} stopped it");
                assert_eq!(
                    answer.unwrap_err().code(),
                    "INVALID_MANIFEST",
                    "{operation}"
                );
            }
            daemon.shutdown().await;
        };
        let calls = crate::sandbox::TEST_NO_VM.scope(true, calls);
        Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache.path().to_path_buf(), calls)).await;
    }

    /// `--no-vm`: the bundle `web` runs the command of its manifest. A version without one, or with
    /// an `env` that cannot be read, is refused while the version before it still runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn without_vms_no_call_stops_a_bundle_for_a_version_that_cannot_start() {
        use sha2::{Digest, Sha256};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("web")).unwrap();
        let start = format!("echo $$ > {}/web/pid; exec sleep 60", root.display());
        let archive = move |version: &str| {
            let manifest = match version {
                "0.2.0" => "name: web\n".to_string(),
                "0.3.0" => format!("env: {{MINE: [1]}}\nscripts: {{start: '{start}'}}\n"),
                _ => format!("env: {{MINE: '1'}}\nscripts: {{start: '{start}'}}\n"),
            };
            archive_of(crate::registry::BUNDLE_MANIFEST, 0o644, manifest.as_bytes())
        };
        let server = MockServer::start().await;
        for version in ["0.1.0", "0.2.0", "0.3.0"] {
            Mock::given(matchers::path(format!("/bundle/{version}")))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(archive(version)))
                .mount(&server)
                .await;
        }
        let uri = server.uri();
        Mock::given(matchers::path("/resolve"))
            .respond_with(move |request: &wiremock::Request| {
                let asked: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let version = asked["version"].as_str().unwrap();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "graph": [{
                    "name": "web", "version": version, "type": "bundle",
                    "author": { "handle": "acme" },
                    "archive_url": format!("{uri}/bundle/{version}"),
                    "sha256": hex::encode(Sha256::digest(archive(version))),
                }]}))
            })
            .mount(&server)
            .await;
        let path = root.join("worker-compose.yaml");
        let text = "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  web:\n    worker: package://api.workers.iii.dev/web\n    version: 0.1.0\n";
        std::fs::write(&path, text).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let calls = async {
            let daemon = connected_daemon("no-vm-bundle", pid_engine(&root).await).await;
            let up = operate(&daemon, &path, "up", "").await.unwrap();
            assert_eq!(up["status"], "ok", "{up}");
            let web = pid_of(&root, "web");
            for (version, code) in [
                ("0.2.0", "MISSING_START_COMMAND"),
                ("0.3.0", "INVALID_MANIFEST"),
            ] {
                // Each asks for the version, or finds it in the file.
                for (operation, in_file) in [
                    ("update web", "0.1.0"),
                    ("add web", "0.1.0"),
                    ("update web", version),
                    ("add web", version),
                    ("restart", version),
                    ("up", version),
                ] {
                    let call = format!("{operation}, {in_file} in the file, to {version}");
                    std::fs::write(&path, text.replace("0.1.0", in_file)).unwrap();
                    let answer = operate(&daemon, &path, operation, version).await;
                    assert!(crate::process::is_running(web), "{call} stopped it");
                    assert_eq!(answer.expect_err(&call).code(), code, "{call}");
                }
            }
            std::fs::write(&path, text).unwrap();
            let done = operate(&daemon, &path, "restart web", "").await.unwrap();
            assert_eq!(done["status"], "ok", "{done}");
            daemon.shutdown().await;
        };
        let calls = crate::sandbox::TEST_NO_VM.scope(true, calls);
        let calls = crate::registry::TEST_REGISTRY.scope(server.uri(), calls);
        Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache.path().to_path_buf(), calls)).await;
    }

    /// The rebuild of `web` passes, then the restart is refused, as an `env_file` of `job` went
    /// meanwhile, or it is cancelled while it fetches a package again. Nothing stops, and `web` has
    /// its new files: a restart of it starts them.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_update_that_ends_between_its_rebuild_and_its_restart_keeps_the_new_files() {
        for cancel in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            let cached = cache.path().to_path_buf();
            let calls = async {
                let (server, path, daemon, _) =
                    running_package_project(&root, &["web", "job"]).await;
                let calls = async {
                    let (at, away) = (root.display(), root.join("away"));
                    std::fs::create_dir(&away).unwrap();
                    std::fs::write(root.join("one.env"), "").unwrap();
                    let taken = match cancel {
                        true => format!("{}/job-*", cached.display()),
                        false => format!("{at}/one.env"),
                    };
                    let take = format!("(grep -q 0.2.0 iii.worker.yaml && mv {taken} {at}/away)");
                    let build = format!("build: 'test ! -e {at}/fail-web");
                    let build_and_take = build.replace("'test", &format!("'{take}; test"));
                    edit_text(&path, &build, &build_and_take);
                    edit_text(&path, "  job:\n", "  job:\n    env_file: [./one.env]\n");
                    let up = operate(&daemon, &path, "up", "").await.unwrap();
                    assert_eq!(up["status"], "ok", "{up}");

                    let pids = ["web", "job"].map(|key| pid_of(&root, key));
                    let fetched = async || {
                        let all = server.received_requests().await.unwrap();
                        let job = all
                            .iter()
                            .filter(|one| one.url.path() == "/bundle/job/0.1.0");
                        job.count()
                    };
                    let before = fetched().await;
                    let slow = wiremock::ResponseTemplate::new(200);
                    let slow = slow.set_delay(std::time::Duration::from_secs(60));
                    wiremock::Mock::given(wiremock::matchers::path("/bundle/job/0.1.0"))
                        .respond_with(slow)
                        .with_priority(1)
                        .mount(&server)
                        .await;
                    let operation = daemon.operations.create(1).await;
                    let workers = ["web@0.2.0".to_string()];
                    let update = daemon.update(Some(&path), &workers, operation.id().to_string());
                    let cancelled = async {
                        while cancel && fetched().await == before {
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                        if cancel {
                            operation.cancel();
                        }
                    };
                    let error = tokio::join!(update, cancelled).0.unwrap_err();
                    if cancel {
                        let said = error.to_string();
                        assert!(
                            said.contains("rebuilt and not yet restarted: web"),
                            "{said}"
                        );
                    } else {
                        assert_eq!(error.code(), "MISSING_ENV_FILE", "{error}");
                    }
                    assert!(pids.iter().all(|pid| crate::process::is_running(*pid)));

                    let back = if cancel { &cached } else { &root };
                    for entry in std::fs::read_dir(&away).unwrap() {
                        let entry = entry.unwrap();
                        std::fs::rename(entry.path(), back.join(entry.file_name())).unwrap();
                    }
                    let restart = operate(&daemon, &path, "restart web", "").await.unwrap();
                    assert_eq!(restart["status"], "ok", "{restart}");
                    assert_eq!(ran(&root).0, "0.2.0", "cancel={cancel}");
                    assert!(crate::process::is_running(pids[1]), "job restarted too");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            };
            let calls = crate::state::TEST_PACKAGE_CACHE.scope(cache.path().to_path_buf(), calls);
            let limit = std::time::Duration::from_secs(120);
            let ended = tokio::time::timeout(limit, Box::pin(calls)).await;
            assert!(
                ended.is_ok(),
                "cancel={cancel}: the update never came to its restart"
            );
        }
    }

    /// The file names another version while a restart of the project stops its workers: that
    /// version is resolved, locked and started.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_restart_of_the_project_starts_a_file_that_changed_while_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        let calls = async {
            let (server, path, daemon, _) = running_package_project(&root, &["web"]).await;
            let calls = async {
                let plan = daemon.plan_restart(&path, "restart").await.unwrap();
                edit_text(&path, "0.1.0", "0.2.0");
                let restart = Box::pin(daemon.restart_project(&path, plan, "restart"));
                let (_, restarted) = restart.await.unwrap();
                assert_eq!(restarted.status, OpStatus::Ok, "{restarted:?}");
                assert_eq!(ran(&root).0, "0.2.0");
                let lock = std::fs::read_to_string(crate::lockfile::lock_path(&path)).unwrap();
                assert!(lock.contains("0.2.0"), "{lock}");
            };
            crate::registry::TEST_REGISTRY
                .scope(server.uri(), calls)
                .await;
            daemon.shutdown().await;
        };
        let cache = cache.path().to_path_buf();
        Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
    }

    /// `job` started after `z`, and `z` after `y`. A person takes the edge of `job`, or `job`, out
    /// of the file, then an update of `web` takes `y` and `z` out. Its retry leaves both to the
    /// next `compose::up`, as `job` still runs what needs them.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_retried_update_leaves_what_a_running_worker_started_after() {
        for gone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            let calls = async {
                let (server, path, daemon, _) =
                    running_package_project(&root, &["web", "job", "y", "z"]).await;
                let calls = async {
                    let lock_path = crate::lockfile::lock_path(&path);
                    let lock = std::fs::read_to_string(&lock_path).unwrap();
                    let graph = "graphs:\n  web:\n  - web\n  - y\n  - z\n";
                    std::fs::write(&lock_path, format!("{lock}{graph}")).unwrap();
                    let need = "    start_after: [z]\n";
                    let mark = "  # added by compose::add\n";
                    edit_text(&path, "  y:\n", &format!("{need}{mark}  y:\n"));
                    let text = std::fs::read_to_string(&path).unwrap();
                    let text = text.replace("  z:\n", &format!("{mark}  z:\n"));
                    std::fs::write(&path, format!("{text}    start_after: [y]\n")).unwrap();
                    let up = operate(&daemon, &path, "up", "0.1.0").await.unwrap();
                    assert_eq!(up["status"], "ok", "{up}");

                    let pids = ["job", "y", "z"].map(|key| pid_of(&root, key));
                    let run = || pids.map(crate::process::is_running);
                    let text = std::fs::read_to_string(&path).unwrap();
                    let (job, y) = (text.find("  job:\n").unwrap(), text.find(mark).unwrap());
                    let edited = match gone {
                        true => format!("{}{}", &text[..job], &text[y..]),
                        false => text.replace(need, "    environment: {LABEL: free}\n"),
                    };
                    std::fs::write(&path, edited).unwrap();
                    std::fs::write(root.join("fail-web"), "").unwrap();
                    let failed = operate(&daemon, &path, "update web", "0.2.0")
                        .await
                        .unwrap();
                    assert_eq!(failed["status"], "failed", "{failed}");
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(
                        !text.contains("  y:\n") && !text.contains("  z:\n"),
                        "{text}"
                    );
                    std::fs::remove_file(root.join("fail-web")).unwrap();

                    let retry = operate(&daemon, &path, "update web", "0.2.0")
                        .await
                        .unwrap();
                    assert_eq!(retry["status"], "ok", "{retry}");
                    assert_eq!(ran(&root).0, "0.2.0");
                    assert_eq!(run(), [true; 3], "gone={gone}: {retry}");
                    let up = operate(&daemon, &path, "up", "0.2.0").await.unwrap();
                    assert_eq!(up["status"], "ok", "{up}");
                    assert_eq!(run(), [false; 3], "gone={gone}: {up}");
                    assert_eq!(crate::process::is_running(pid_of(&root, "job")), !gone);
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            };
            let cache = cache.path().to_path_buf();
            Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
        }
    }

    /// An edit of the version of `web`, then a `compose::restart` of `job`, which locks that
    /// version: a `compose::update` of `web` that changes only the selector applies it.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_update_applies_a_version_that_it_found_locked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, _project) =
                    running_package_project(&root, &["web", "job"]).await;
                let calls = async {
                    let web = pid_of(&root, "web");
                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::write(&path, text.replacen("0.1.0", "0.2.0", 1)).unwrap();
                    let restart = daemon.restart(Some(&path), Some("job"), "restart".into());
                    assert!(!restart.await.unwrap().is_failed());
                    let selector = ["web@^0.2".to_string()];
                    let update = daemon.update(Some(&path), &selector, "update".into());
                    let update = update.await.unwrap();
                    assert!(!update.is_failed(), "{update:?}");
                    assert!(
                        !crate::process::is_running(web),
                        "web runs 0.1.0: {update:?}"
                    );
                    let up = daemon.up(Some(&path), None, "up".into()).await.unwrap();
                    assert!(!up.changed, "{up:?}");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            })
            .await;
    }

    /// An edit of `a` before a `compose::add`, then the entry of `a` leaves the file for the time
    /// of a `compose::remove` and comes back as edited: the next `compose::up` applies the edit.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_applies_the_edit_of_an_entry_taken_out_and_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let workers = [("a", "", "a1"), ("b", "", "b1"), ("y", "", "y1")];
        std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
        let daemon = connected_daemon("up-out-back", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                edit_text(&path, "LABEL: a1", "LABEL: a2");
                change_another(&daemon, &path, "add").await;
                let whole = std::fs::read_to_string(&path).unwrap();
                let (start, end) = (whole.find("  a:\n").unwrap(), whole.find("  b:\n").unwrap());
                let entry = whole[start..end].to_string();
                std::fs::write(&path, whole.replace(&entry, "")).unwrap();
                change_another(&daemon, &path, "remove").await;
                edit_text(&path, "containers:\n", &format!("containers:\n{entry}"));
                let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert_eq!(label_of(&root, "a"), "a2", "edit lost: {up:?}");
            })
            .await;
        daemon.shutdown().await;
    }

    /// A `compose::restart` of the project loads it again. The next `compose::up` of the same file
    /// restarts nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_after_a_restart_of_the_project_restarts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let workers = [("a", "", "a1"), ("b", "", "b1")];
        std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
        let daemon = connected_daemon("up-restart-up", pid_engine(&root).await).await;
        let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
        let first = pid_of(&root, "a");
        let plan = daemon.plan_restart(&path, "restart").await.unwrap();
        let restart = daemon.restart_project(&path, plan, "restart").await;
        let (_, restarted) = restart.unwrap();
        assert_eq!(restarted.status, OpStatus::Ok, "{restarted:?}");
        let (a, b) = (pid_of(&root, "a"), pid_of(&root, "b"));
        assert_ne!(a, first);
        let up = daemon.up(Some(&path), None, "again".into()).await.unwrap();
        assert!(!up.changed, "{up:?}");
        assert_eq!((pid_of(&root, "a"), pid_of(&root, "b")), (a, b));
        daemon.shutdown().await;
    }

    /// A new version of `web` by hand, then a `compose::add` of another worker: the add leaves
    /// `web` running, and the next `compose::up` starts the new version, once.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_add_leaves_the_version_edit_of_another_worker_to_the_next_up() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, _project) =
                    running_package_project(&root, &["web", "job"]).await;
                let calls = async {
                    let web = pid_of(&root, "web");
                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::write(&path, text.replacen("0.1.0", "0.2.0", 1)).unwrap();
                    let add = change_another(&daemon, &path, "add").await;
                    assert_eq!(pid_of(&root, "web"), web, "the add restarted web: {add:?}");
                    assert!(crate::process::is_running(web));
                    let up = daemon.up(Some(&path), None, "up".into()).await.unwrap();
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                    let new = pid_of(&root, "web");
                    assert_ne!(new, web, "web runs 0.1.0: {up:?}");
                    let up = daemon.up(Some(&path), None, "again".into()).await.unwrap();
                    assert!(!up.changed, "{up:?}");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            })
            .await;
    }

    /// A new version of `web` by hand, then a `compose::add` or a `compose::remove` of another
    /// worker: `web` keeps the package that it runs, also through a restart by its policy, until
    /// the next `compose::up` starts the new version.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_package_whose_edit_waits_for_the_next_up_keeps_its_files() {
        for by in ["add", "remove"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            let package = root
                .join(".iii/workers/web")
                .join(crate::registry::BUNDLE_MANIFEST);
            let version = || std::fs::read_to_string(&package).unwrap();
            crate::state::TEST_PACKAGE_CACHE
                .scope(cache.path().to_path_buf(), async {
                    let (server, path, daemon, project) =
                        running_package_project(&root, &["web", "y"]).await;
                    let calls = async {
                        let web = pid_of(&root, "web");
                        let text = std::fs::read_to_string(&path).unwrap();
                        std::fs::write(&path, text.replacen("0.1.0", "0.2.0", 1)).unwrap();
                        let outcome = change_another(&daemon, &path, by).await;
                        assert_eq!(pid_of(&root, "web"), web, "{outcome:?}");
                        assert!(
                            version().contains("0.1.0"),
                            "{by} replaced the files of web"
                        );

                        // As the policy of `web` does after a crash.
                        let again = project.restart_one("web", "policy".into()).await;
                        assert_eq!(again.status, OpStatus::Ok, "{again:?}");
                        assert!(version().contains("0.1.0"));
                        let web = pid_of(&root, "web");
                        let up = daemon.up(Some(&path), None, "up".into()).await.unwrap();
                        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                        assert_ne!(pid_of(&root, "web"), web, "web runs 0.1.0: {up:?}");
                        assert!(version().contains("0.2.0"));
                        let up = daemon.up(Some(&path), None, "again".into()).await.unwrap();
                        assert!(!up.changed, "{up:?}");
                    };
                    crate::registry::TEST_REGISTRY
                        .scope(server.uri(), calls)
                        .await;
                    daemon.shutdown().await;
                })
                .await;
        }
    }

    /// `web` is stopped, and gets a new version by hand: a `compose::remove` of another worker,
    /// which starts it, starts the new version.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_remove_starts_the_new_version_of_a_stopped_package_worker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, project) =
                    running_package_project(&root, &["web", "y"]).await;
                let calls = async {
                    let first = pid_of(&root, "web");
                    let down = daemon.down(Some(&path), Some("web"), "down".into()).await;
                    assert!(down.unwrap().changed);
                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::write(&path, text.replacen("0.1.0", "0.2.0", 1)).unwrap();
                    change_another(&daemon, &path, "remove").await;
                    assert!(project.is_running("web").await);
                    assert_ne!(pid_of(&root, "web"), first);
                    let built = root.join(".iii/build/web/build.json");
                    let built = std::fs::read_to_string(built).unwrap();
                    assert!(built.contains("0.2.0"), "web started from 0.1.0: {built}");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            })
            .await;
    }

    /// A new version of `web` by hand, then the same `compose::add` of another worker two times:
    /// the second one has nothing to do, and leaves `web` to the next `compose::up` too.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_add_done_again_leaves_the_version_edit_of_another_worker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, _project) =
                    running_package_project(&root, &["web", "job"]).await;
                let calls = async {
                    let web = pid_of(&root, "web");
                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::write(&path, text.replacen("0.1.0", "0.2.0", 1)).unwrap();
                    change_another(&daemon, &path, "add").await;
                    let add = change_another(&daemon, &path, "add").await;
                    assert!(!add.changed, "{add:?}");
                    assert_eq!(pid_of(&root, "web"), web, "the add restarted web: {add:?}");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            })
            .await;
    }

    /// A `compose::add` that changes only the environment of the declared package worker `web`
    /// restarts it in place, once. The next `compose::up` has nothing to do.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_add_of_fields_of_a_running_package_worker_restarts_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, _project) =
                    running_package_project(&root, &["web", "job"]).await;
                let calls = async {
                    let web = pid_of(&root, "web");
                    let new = serde_json::json!({ "worker": "package://api.workers.iii.dev/web",
                        "version": "0.1.0", "environment": { "LABEL": "w2" } });
                    let new =
                        crate::edit::WorkerInput::Definition(new.as_object().unwrap().clone());
                    let add = daemon
                        .add_configured(Some(&path), &[new], "add".into())
                        .await
                        .unwrap();
                    assert!(!add.is_failed(), "{add:?}");
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(text.contains("w2"), "{text}");
                    assert_ne!(pid_of(&root, "web"), web, "without the new value: {add:?}");
                    let up = daemon.up(Some(&path), None, "up".into()).await.unwrap();
                    assert!(!up.changed, "{up:?}");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            })
            .await;
    }

    /// An edited worker that was stopped, and that a `compose::add` of it starts from the edited
    /// declaration: the next `compose::up` does not restart it.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_restarts_no_edited_worker_that_an_add_started() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let workers = [("a", "", "a1"), ("y", "", "y1")];
        std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
        let daemon = connected_daemon("up-down-add", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                edit_text(&path, "LABEL: a1", "LABEL: a2");
                change_another(&daemon, &path, "add").await;
                let down = daemon.down(Some(&path), Some("a"), "down".into()).await;
                assert_eq!(down.unwrap().status, OpStatus::Ok);
                let same = serde_json::json!({ "worker": "path://./a" });
                let same = crate::edit::WorkerInput::Definition(same.as_object().unwrap().clone());
                let add = daemon
                    .add_configured(Some(&path), &[same], "add-a".into())
                    .await
                    .unwrap();
                assert!(!add.is_failed(), "{add:?}");
                assert_eq!(label_of(&root, "a"), "a2", "{add:?}");
                let a = pid_of(&root, "a");
                assert!(crate::process::is_running(a));
                let up = daemon.up(Some(&path), None, "up".into()).await.unwrap();
                assert_eq!(pid_of(&root, "a"), a, "a restarted once more: {up:?}");
            })
            .await;
        daemon.shutdown().await;
    }

    /// `a` leaves the file by hand and still runs, then a `compose::add` of `a` with another
    /// declaration: it runs the new one after the add.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_add_of_a_running_worker_with_no_entry_runs_the_new_declaration() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let workers = [("a", "", "a1"), ("y", "", "y1")];
        std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
        let daemon = connected_daemon("add-again", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                std::fs::write(&path, label_project(&root, "", &[("y", "", "y1")])).unwrap();
                let run = format!(
                    "echo $$LABEL > {0}/a/label; echo $$$$ > {0}/a/pid; exec sleep 60",
                    root.display()
                );
                let new = serde_json::json!({ "worker": "path://./a",
                    "environment": { "LABEL": "a2" }, "scripts": { "run": run } });
                let new = crate::edit::WorkerInput::Definition(new.as_object().unwrap().clone());
                let add = daemon
                    .add_configured(Some(&path), &[new], "add-a".into())
                    .await
                    .unwrap();
                assert!(!add.is_failed(), "{add:?}");
                assert_eq!(label_of(&root, "a"), "a2", "{add:?}");
                let up = daemon.up(Some(&path), None, "up".into()).await.unwrap();
                assert!(!up.changed, "{up:?}");
            })
            .await;
        daemon.shutdown().await;
    }

    /// The package worker `web` leaves the file by hand and still runs: a `compose::add` of another
    /// worker keeps its directory, and the `compose::up` that removes `web` deletes it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_directory_of_a_package_with_no_entry_stays_while_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, project) =
                    running_package_project(&root, &["web", "job"]).await;
                let calls = async {
                    let web = pid_of(&root, "web");
                    assert!(root.join(".iii/workers/web").exists());
                    let text = std::fs::read_to_string(&path).unwrap();
                    let (from, to) = (
                        text.find("  web:\n").unwrap(),
                        text.find("  job:\n").unwrap(),
                    );
                    std::fs::write(&path, format!("{}{}", &text[..from], &text[to..])).unwrap();
                    change_another(&daemon, &path, "add").await;
                    assert!(crate::process::is_running(web) && project.is_running("web").await);
                    assert!(root.join(".iii/workers/web").exists());
                    let up = daemon.up(Some(&path), None, "up".into()).await.unwrap();
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                    assert!(!crate::process::is_running(web));
                    assert!(!root.join(".iii/workers/web").exists());
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            })
            .await;
    }

    /// `web` runs 0.1.0 of `^0`. An edit to 0.2.0, which a `compose::restart` of `job` locks, then
    /// a `compose::update` back to `^0`: the update starts 0.2.0.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_update_to_the_first_selector_applies_the_locked_version() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, _project) =
                    running_package_project(&root, &["web", "job"]).await;
                let calls = async {
                    let lock_path = crate::lockfile::lock_path(&path);
                    let down = daemon.down(Some(&path), None, "down".into()).await.unwrap();
                    assert_eq!(down.status, OpStatus::Ok);
                    daemon.forget(&path).await;
                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::write(&path, text.replacen("\"0.1.0\"", "\"^0\"", 1)).unwrap();
                    let lock = std::fs::read_to_string(&lock_path).unwrap();
                    let at = lock.find("  web:\n").unwrap();
                    let (head, tail) = lock.split_at(at);
                    let tail = tail.replacen("requested: 0.1.0", "requested: ^0", 1);
                    std::fs::write(&lock_path, format!("{head}{tail}")).unwrap();
                    let up = daemon.up(Some(&path), None, "range".into()).await.unwrap();
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                    let web = pid_of(&root, "web");
                    let version = async || {
                        let project = daemon.loaded_project(&path).await.unwrap();
                        project.held_file().await.containers["web"]
                            .resolved_package
                            .as_ref()
                            .unwrap()
                            .version
                            .clone()
                    };
                    assert_eq!(version().await, "0.1.0");

                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::write(&path, text.replacen("\"^0\"", "\"0.2.0\"", 1)).unwrap();
                    let restart = daemon.restart(Some(&path), Some("job"), "restart".into());
                    assert!(!restart.await.unwrap().is_failed());
                    let update = daemon
                        .update(Some(&path), &["web@^0".to_string()], "update".into())
                        .await
                        .unwrap();
                    assert!(!update.is_failed(), "{update:?}");
                    assert!(
                        !crate::process::is_running(web),
                        "web runs 0.1.0: {update:?}"
                    );
                    assert_eq!(version().await, "0.2.0");
                    let up = daemon.up(Some(&path), None, "up".into()).await.unwrap();
                    assert!(!up.changed, "{up:?}");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            })
            .await;
    }

    /// A `compose::add` of `web@0.2.0` whose build fails leaves `web` on 0.1.0. Once the build
    /// works, `compose::up` starts 0.2.0.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_finishes_an_add_whose_build_failed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let (server, path, daemon, _project) =
                    running_package_project(&root, &["web", "job"]).await;
                let calls = async {
                    let web = pid_of(&root, "web");
                    std::fs::write(root.join("fail-web"), "").unwrap();
                    let add = daemon
                        .add(Some(&path), &["web@0.2.0".to_string()], "add".into())
                        .await
                        .unwrap();
                    assert!(add.is_failed(), "{add:?}");
                    assert!(crate::process::is_running(web));
                    std::fs::remove_file(root.join("fail-web")).unwrap();
                    let up = daemon.up(Some(&path), None, "up".into()).await.unwrap();
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                    assert!(!crate::process::is_running(web), "web runs 0.1.0: {up:?}");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            })
            .await;
    }

    /// What a process of the package worker `web` got when it started: its version, its `LABEL`,
    /// and whether it has the effect set `read-only`.
    #[cfg(unix)]
    type Ran = (String, String, bool);

    #[cfg(unix)]
    fn ran(root: &Path) -> Ran {
        let read = |name: &str| std::fs::read_to_string(root.join("web").join(name)).unwrap();
        let version = read("version").trim().trim_start_matches("# ").to_string();
        let allowed_effects = read("fx.json").contains("read-only");
        (version, read("label").trim().to_string(), allowed_effects)
    }

    /// Runs `operation` on the project of `path`, whose `web` the file gives `version`. Returns
    /// the public answer. Each call is a future of its own on the heap: together they are more than
    /// the stack of a test thread holds.
    #[cfg(unix)]
    fn operate<'a>(
        daemon: &'a Daemon,
        path: &'a Path,
        operation: &'a str,
        version: &str,
    ) -> futures::future::LocalBoxFuture<'a, Result<serde_json::Value>> {
        fn answer<'a, T: serde::Serialize + 'a>(
            call: impl std::future::Future<Output = Result<T>> + 'a,
        ) -> futures::future::LocalBoxFuture<'a, Result<serde_json::Value>> {
            let call = Box::pin(call);
            Box::pin(async move { Ok(serde_json::to_value(call.await?).unwrap()) })
        }
        let (id, file) = (operation.to_string(), Some(path));
        let web = [format!("web@{version}")];
        let job = |version: &str| [format!("job@{version}")];
        let add =
            |workers: [String; 1], id| answer(async move { daemon.add(file, &workers, id).await });
        let update = |workers: [String; 1], id| {
            answer(async move { daemon.update(file, &workers, id).await })
        };
        match operation {
            "up" => answer(daemon.up(file, None, id)),
            "up web" => answer(daemon.up(file, Some("web"), id)),
            "up job" => answer(daemon.up(file, Some("job"), id)),
            "add web" => add(web, id),
            "add job" => add(job("0.1.0"), id),
            "add n" => answer(async move {
                let path = path.canonicalize().unwrap();
                let root = path.parent().unwrap();
                std::fs::create_dir_all(root.join("n")).unwrap();
                let run = format!("echo $$$$ > {}/n/pid; exec sleep 60", root.display());
                let new = serde_json::json!({ "worker": "path://./n", "scripts": { "run": run } });
                let new = crate::edit::WorkerInput::Definition(new.as_object().unwrap().clone());
                daemon.add_configured(file, &[new], id).await
            }),
            "update web" => update(web, id),
            "update job" => update(job("0.1.0"), id),
            "update job to 0.2.0" => update(job("0.2.0"), id),
            "remove y" => {
                answer(async move { daemon.remove(file, &["y".into()], id, false).await })
            }
            "restart web" => answer(daemon.restart(file, Some("web"), id)),
            "restart job" => answer(daemon.restart(file, Some("job"), id)),
            "restart" => answer(daemon.restart(file, None, id)),
            "build web" | "build" => answer(async move {
                let worker = (operation == "build web").then_some("web");
                let run = daemon.build(file, worker, id).await?;
                let built = |status| status == crate::lifecycle::BuildStatus::Built;
                let ok = !run.cancelled && run.results.iter().all(|result| built(result.status));
                Ok(serde_json::json!({ "status": if ok { "ok" } else { "failed" } }))
            }),
            other => unreachable!("{other}"),
        }
    }

    /// The version of `web` in `compose::status`.
    #[cfg(unix)]
    async fn shown_version(daemon: &Daemon, path: &Path) -> String {
        let project = daemon.loaded_project(path).await.unwrap();
        let status = project.status().await.unwrap();
        let web = status.into_iter().find(|shown| shown.container == "web");
        web.unwrap().version.unwrap()
    }

    /// What an operation does with the running `web` that an edit by hand changed.
    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq)]
    enum Does {
        /// `web` keeps running as it is.
        Nothing,
        /// `web` restarts from the declaration that it ran.
        Restarts,
        /// `web` restarts from the file.
        Applies,
    }

    #[cfg(unix)]
    const OPERATIONS: [(&str, Does); 15] = [
        ("up", Does::Applies),
        ("up web", Does::Applies),
        ("up job", Does::Nothing),
        ("add web", Does::Applies),
        ("add job", Does::Nothing),
        ("add n", Does::Nothing),
        ("update web", Does::Applies),
        ("update job", Does::Nothing),
        // An update that moves a package restarts the project.
        ("update job to 0.2.0", Does::Applies),
        ("remove y", Does::Nothing),
        ("restart web", Does::Restarts),
        ("restart job", Does::Nothing),
        ("restart", Does::Applies),
        ("build web", Does::Nothing),
        ("build", Does::Nothing),
    ];

    /// One cell: the edit of `web` from `from` to `to`, which gives it `new`, then `operation`,
    /// right after it or after the first `add n`. Returns what is wrong.
    #[cfg(unix)]
    async fn operation_on_an_open_edit(
        (from, to): (&str, &str),
        new: Ran,
        (operation, does): (&str, Does),
        after_add: bool,
    ) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let cache = tempfile::tempdir().unwrap();
        let old: Ran = ("0.1.0".into(), String::new(), false);
        let mut wrong = Vec::new();
        let mut check = |what: &str, found: String, wanted: String| {
            if found != wanted {
                let after = if after_add { " after `add n`" } else { "" };
                wrong.push(format!(
                    "{to:?}, `{operation}`{after}: {what} is {found}, not {wanted}"
                ));
            }
        };
        let calls = async {
            let (server, path, daemon, _) =
                running_package_project(&root, &["web", "job", "y"]).await;
            let calls = async {
                let text = std::fs::read_to_string(&path).unwrap();
                std::fs::write(&path, text.replacen(from, to, 1)).unwrap();
                if after_add {
                    let add = operate(&daemon, &path, "add n", &new.0);
                    add.await.unwrap();
                }
                let before = pid_of(&root, "web");

                let answer = operate(&daemon, &path, operation, &new.0);
                let answer = answer.await.unwrap();

                let pid = pid_of(&root, "web");
                let restarts = does != Does::Nothing;
                let runs = if does == Does::Applies { &new } else { &old };
                check(
                    "the process",
                    format!("{:?}", ran(&root)),
                    format!("{runs:?}"),
                );
                check(
                    "the restart",
                    (pid != before).to_string(),
                    restarts.to_string(),
                );
                check(
                    "running",
                    crate::process::is_running(pid).to_string(),
                    "true".into(),
                );
                check("the status", answer["status"].to_string(), "\"ok\"".into());
                // `compose::up` names each worker, another call the one it is for and the others
                // that it changed.
                let named = answer["worker"] == "web" || operation == "restart web";
                let changed = match answer["containers"].as_array() {
                    Some(containers) => containers
                        .iter()
                        .any(|result| result["container"] == "web" && result["changed"] == true),
                    None if named => answer["changed"] == true,
                    None => answer["affected_workers"].to_string().contains("\"web\""),
                };
                check(
                    "the change in the answer",
                    changed.to_string(),
                    restarts.to_string(),
                );
                if answer["worker"] == "web" && !answer["version"].is_null() {
                    let version = answer["version"].as_str().unwrap().to_string();
                    check("the version in the answer", version, runs.0.clone());
                }
                let files = root.join(".iii/workers/web");
                let files = std::fs::read_to_string(files.join(crate::registry::BUNDLE_MANIFEST));
                let files = files.unwrap().lines().last().unwrap().to_string();
                check("the directory", files, format!("# {}", runs.0));
                let record = crate::registry::read_project_packages(&root)
                    .unwrap()
                    .unwrap();
                let record = record.containers["web"].version.clone();
                check("the record", record, runs.0.clone());
                let shown = shown_version(&daemon, &path).await;
                check("the version in the status", shown, runs.0.clone());
                let held = daemon
                    .loaded_project(&path)
                    .await
                    .unwrap()
                    .held_file()
                    .await;
                let held = &held.containers["web"];
                let held: Ran = (
                    held.resolved_package.as_ref().unwrap().version.clone(),
                    held.environment.get("LABEL").cloned().unwrap_or_default(),
                    !held.fx.allowed_effects().is_empty(),
                );
                check(
                    "the held declaration",
                    format!("{held:?}"),
                    format!("{runs:?}"),
                );

                // Whatever the operation left, one `up` finishes it.
                let up = operate(&daemon, &path, "up", &new.0).await.unwrap();
                check("the last `up`", up["status"].to_string(), "\"ok\"".into());
                check(
                    "the process",
                    format!("{:?}", ran(&root)),
                    format!("{new:?}"),
                );
                let up = operate(&daemon, &path, "up", &new.0).await.unwrap();
                check(
                    "a change by one more `up`",
                    up["changed"].to_string(),
                    "false".into(),
                );
            };
            crate::registry::TEST_REGISTRY
                .scope(server.uri(), calls)
                .await;
            daemon.shutdown().await;
        };
        let cache = cache.path().to_path_buf();
        Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
        wrong
    }

    /// Every operation on an open edit of the running `web`. What `web` runs, its files and their
    /// record in `.iii/workers/`, and the declaration that Compose holds change together, when the
    /// operation restarts `web`, and the answer says so.
    #[cfg(unix)]
    async fn every_operation_on_an_open_edit(edit: (&str, &str), new: (&str, &str, bool)) {
        use futures::StreamExt;
        let new: Ran = (new.0.into(), new.1.into(), new.2);
        let cells = [false, true].into_iter().flat_map(|after_add| {
            let new = &new;
            OPERATIONS.map(move |row| operation_on_an_open_edit(edit, new.clone(), row, after_add))
        });
        let cells = futures::stream::iter(cells).buffer_unordered(6);
        let wrong: Vec<String> = cells.map(futures::stream::iter).flatten().collect().await;
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn every_operation_on_an_open_edit_of_the_version() {
        let edit = ("\"0.1.0\"", "\"0.2.0\"");
        every_operation_on_an_open_edit(edit, ("0.2.0", "", false)).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn every_operation_on_an_open_edit_of_the_environment() {
        let edit = (
            "    scripts:\n",
            "    environment: {LABEL: new}\n    scripts:\n",
        );
        every_operation_on_an_open_edit(edit, ("0.1.0", "new", false)).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn every_operation_on_an_open_edit_of_the_effect_sets() {
        let edit = (
            "    scripts:\n",
            "    fx: {allowed_effects: [read-only]}\n    scripts:\n",
        );
        every_operation_on_an_open_edit(edit, ("0.1.0", "", true)).await;
    }

    /// A rebuild that fails leaves `web` running, with the files of the new version in place: a
    /// `compose::build` and a `compose::restart` of `web` finish it by hand.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_build_and_a_restart_by_hand_finish_a_failed_rebuild() {
        for operation in ["add web", "update web", "up"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            let calls = async {
                let (server, path, daemon, _) =
                    running_package_project(&root, &["web", "job"]).await;
                let calls = async {
                    if operation == "up" {
                        let text = std::fs::read_to_string(&path).unwrap();
                        std::fs::write(&path, text.replacen("0.1.0", "0.2.0", 1)).unwrap();
                    }
                    std::fs::write(root.join("fail-web"), "").unwrap();
                    let failed = operate(&daemon, &path, operation, "0.2.0");
                    let failed = failed.await.unwrap();
                    assert_eq!(failed["status"], "failed", "{operation}: {failed}");
                    assert_eq!(ran(&root).0, "0.1.0", "{operation}");
                    assert_eq!(shown_version(&daemon, &path).await, "0.1.0", "{operation}");
                    std::fs::remove_file(root.join("fail-web")).unwrap();
                    for by_hand in ["build web", "restart web"] {
                        let done = operate(&daemon, &path, by_hand, "0.2.0");
                        let done = done.await.unwrap();
                        assert_eq!(done["status"], "ok", "{operation}, {by_hand}: {done}");
                    }
                    assert_eq!(ran(&root).0, "0.2.0", "{operation}");
                    assert_eq!(shown_version(&daemon, &path).await, "0.2.0", "{operation}");
                    let up = daemon.up(Some(&path), None, "last".into()).await.unwrap();
                    assert!(!up.changed, "{operation}: {up:?}");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            };
            let cache = cache.path().to_path_buf();
            Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
        }
    }

    /// An edit of `fx.trust.authors`, then an update of `web` whose rebuild fails: a restart of
    /// `web` by its policy runs the new package with the trust of the file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_restart_after_a_failed_rebuild_runs_with_the_trust_of_the_file() {
        const TRUST: &str = "fx: {trust: {authors: [acme]}}\n";
        for (before, after, ceiling) in [(TRUST, "", "self-declared"), ("", TRUST, "confirmed")] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            let calls = async {
                let (server, path, daemon, project) =
                    running_package_project(&root, &["web"]).await;
                let calls = async {
                    let text = std::fs::read_to_string(&path).unwrap();
                    std::fs::write(&path, format!("{before}{text}")).unwrap();
                    let up = operate(&daemon, &path, "up", "0.1.0").await.unwrap();
                    assert_eq!(up["status"], "ok", "{up}");

                    std::fs::write(&path, format!("{after}{text}")).unwrap();
                    std::fs::write(root.join("fail-web"), "").unwrap();
                    let update = operate(&daemon, &path, "update web", "0.2.0");
                    let update = update.await.unwrap();
                    assert_eq!(update["status"], "failed", "{update}");
                    std::fs::remove_file(root.join("fail-web")).unwrap();
                    let again = project.restart_one("web", "policy".into()).await;
                    assert_eq!(again.status, OpStatus::Ok, "{again:?}");

                    assert_eq!(ran(&root).0, "0.2.0");
                    let fx = std::fs::read_to_string(root.join("web/fx.json")).unwrap();
                    assert!(fx.contains(&format!("\"{ceiling}\"")), "{after:?}: {fx}");
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                daemon.shutdown().await;
            };
            let cache = cache.path().to_path_buf();
            Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
        }
    }

    /// A compose file named through a link to its folder: each call reads the same declarations, so
    /// none restarts a worker that did not change.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_named_through_a_link_restarts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("project");
        std::fs::create_dir(&root).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let path = link.join("worker-compose.yaml");
        let workers = [("a", "", "a1"), ("y", "", "y1")];
        std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
        let daemon = connected_daemon("through-a-link", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                change_another(&daemon, &path, "add").await;
                let pids = || ["a", "n"].map(|key| pid_of(&root, key));
                let before = pids();
                let add = change_another(&daemon, &path, "add").await;
                assert!(!add.changed, "{add:?}");
                change_another(&daemon, &path, "remove").await;
                let up = daemon.up(Some(&path), None, "last".into()).await.unwrap();
                assert!(!up.changed, "{up:?}");
                assert_eq!(pids(), before);
            })
            .await;
        daemon.shutdown().await;
    }

    /// The compose file at `path` as a call names it: `direct`, through a link to its `folder`, or
    /// by a link to the `file`. The link is in `dir`.
    #[cfg(unix)]
    fn named_as(kind: &str, path: &Path, dir: &Path) -> PathBuf {
        let link = |to: &Path, name: &str| {
            std::os::unix::fs::symlink(to, dir.join(name)).unwrap();
            dir.join(name)
        };
        match kind {
            "direct" => path.to_path_buf(),
            "folder" => link(path.parent().unwrap(), "linked").join("worker-compose.yaml"),
            "file" => link(path, "worker-compose.yaml"),
            other => unreachable!("{other}"),
        }
    }

    /// However a call names the compose file, it answers and writes the same, and restarts the
    /// same workers. `y` is a dependency that `web` brought, as only the lock says.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn each_name_of_a_compose_file_gives_the_same() {
        use sha2::{Digest, Sha256};
        use wiremock::{Mock, ResponseTemplate, matchers};
        const STEPS: [&str; 10] = [
            "update web",
            "check",
            "update",
            "check",
            "add n",
            "add n",
            "restart job",
            "remove n",
            "up",
            "remove web",
        ];
        let mut direct = Vec::new();
        for kind in ["direct", "folder", "file"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let links = tempfile::tempdir().unwrap();
            let cache = tempfile::tempdir().unwrap();
            let calls = async {
                let (server, path, daemon, _) =
                    running_package_project(&root, &["web", "job", "y"]).await;
                let uri = server.uri();
                Mock::given(matchers::path("/resolve"))
                    .and(matchers::body_partial_json(
                        serde_json::json!({ "worker": "web" }),
                    ))
                    .respond_with(move |_: &wiremock::Request| {
                        let node = |name: &str, version: &str| {
                            serde_json::json!({
                                "name": name, "version": version, "type": "bundle",
                                "author": { "handle": "acme" },
                                "archive_url": format!("{uri}/bundle/{name}/{version}"),
                                "sha256": hex::encode(Sha256::digest(bundle(name, version))),
                            })
                        };
                        ResponseTemplate::new(200).set_body_json(serde_json::json!({
                            "graph": [node("web", "0.2.0"), node("y", "0.1.0")],
                            "edges": [{ "from": "web", "to": "y" }],
                        }))
                    })
                    .with_priority(1)
                    .mount(&server)
                    .await;
                edit_text(&path, "  y:\n", "  # added by compose::add\n  y:\n");
                let named = named_as(kind, &path, links.path());
                let mut seen = Vec::new();
                let steps = async {
                    for step in STEPS {
                        let pids = || ["web", "job", "y"].map(|key| pid_of(&root, key));
                        let before = pids();
                        let answer = match step {
                            "check" => {
                                let plan = daemon.update_check(Some(&named), &[]).await;
                                serde_json::to_value(plan.unwrap()).unwrap()
                            }
                            "update" => {
                                let update = daemon.update(Some(&named), &[], step.into()).await;
                                serde_json::to_value(update.unwrap()).unwrap()
                            }
                            "remove n" | "remove web" => {
                                let key = [step.trim_start_matches("remove ").to_string()];
                                let remove = daemon.remove(Some(&named), &key, step.into(), false);
                                serde_json::to_value(remove.await.unwrap()).unwrap()
                            }
                            _ => operate(&daemon, &named, step, "0.2.0").await.unwrap(),
                        };
                        let files = [path.clone(), crate::lockfile::lock_path(&path)];
                        let [text, lock] = files.map(|file| std::fs::read_to_string(file).unwrap());
                        let same = before == pids();
                        let step = format!("{step}: {answer}, no restart {same}\n{text}\n{lock}");
                        let step = step.replace(&server.uri(), "REGISTRY");
                        seen.push(step.replace(root.to_str().unwrap(), "ROOT"));
                    }
                };
                crate::registry::TEST_REGISTRY
                    .scope(server.uri(), steps)
                    .await;
                daemon.shutdown().await;
                seen
            };
            let cache = cache.path().to_path_buf();
            let seen = Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await;
            if kind == "direct" {
                direct = seen;
                continue;
            }
            for (seen, direct) in seen.iter().zip(&direct) {
                assert_eq!(seen, direct, "{kind}");
            }
        }
        let changed = |step: usize| !direct[step].contains("\"changed\":false");
        assert_eq!(
            [1, 3, 4, 5, 8].map(changed),
            [true, false, true, false, false]
        );
        assert!(direct[8].contains("graphs:"), "{}", direct[8]);
    }

    /// The same for the sandbox adapter, which the first VM worker brings and the last one takes.
    #[cfg(unix)]
    #[tokio::test]
    async fn each_name_of_a_compose_file_gives_the_same_adapter() {
        let server = crate::sandbox::tests::adapter_registry(&adapter_archive()).await;
        let registry = &crate::registry::TEST_REGISTRY;
        let mut direct = Vec::new();
        for kind in ["direct", "folder", "file"] {
            let (dir, path) = vm_project(
                "containers:\n  api:\n    worker: path://./api\n    scripts: { run: exit 0 }\n",
            );
            std::fs::create_dir(dir.path().join("api")).unwrap();
            let path = path.canonicalize().unwrap();
            let links = tempfile::tempdir().unwrap();
            let named = named_as(kind, &path, links.path());
            let read = || {
                let files = [path.clone(), crate::lockfile::lock_path(&path)];
                files.map(|file| std::fs::read_to_string(file).unwrap_or_default())
            };
            let daemon = Daemon::start(
                "ws://127.0.0.1:1/ws".to_string(),
                format!("adapter-{kind}-{}", uuid::Uuid::new_v4()),
                None,
                EnginePolicy::External,
            );
            let vm = ["./vm".to_string()];
            let add = daemon.add(Some(&named), &vm, "add".into());
            let landed = until_written(&path, registry.scope(server.uri(), add)).await;
            assert!(landed, "{kind}: the add wrote nothing");
            let added = read();
            let adapter = ["sandbox-libkrun@latest".to_string()];
            let check = daemon.update_check(Some(&named), &adapter);
            let check = registry.scope(server.uri(), check).await.unwrap();
            assert!(!check.changed, "{kind}: {check:?}");

            // What a call that changes the adapter holds is what `compose::up` reads.
            let mut edited = added[0].replace("0.5.0", "0.3.1").replace("^0.5", "0.3.1");
            std::fs::write(&path, &edited).unwrap();
            let up = ComposeFile::load(&named).unwrap();
            let mut current = ComposeFile::parse_as_loaded(&edited, &named).unwrap();
            let change = registry.scope(server.uri(), async {
                let mut prepared =
                    crate::lockfile::prepare_metadata(&mut current, &BTreeSet::new())
                        .await
                        .unwrap();
                crate::sandbox::apply_adapter_change(
                    &named,
                    &mut edited,
                    &mut current,
                    "adapter-links",
                    &mut prepared,
                    &mut BTreeSet::new(),
                    &mut BTreeMap::new(),
                    true,
                    false,
                )
                .await
                .unwrap()
            });
            assert!(change.await.is_some(), "{kind}: {edited}");
            assert_eq!(current.path, path, "{kind}");
            let api = [&up, &current].map(|file| &file.containers["api"]);
            assert!(crate::project::edit::same(api[0], api[1]), "{kind}");
            std::fs::write(&path, &added[0]).unwrap();

            let vm = ["vm".to_string()];
            let remove = daemon.remove(Some(&named), &vm, "remove".into(), false);
            let landed = until_written(&path, registry.scope(server.uri(), remove)).await;
            assert!(landed, "{kind}: the removal wrote nothing");
            daemon.shutdown().await;
            let removed = read();
            assert!(
                !removed[0].contains("sandbox-libkrun"),
                "{kind}: {removed:?}"
            );
            let seen = [added, removed];
            if kind == "direct" {
                direct.extend(seen);
            } else {
                assert_eq!(seen[..], direct[..], "{kind}");
            }
        }
    }

    /// A person writes the new worker `n` in the file, and a `compose::add` of it changes nothing
    /// there: it starts `n`.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_add_starts_a_worker_that_a_person_wrote_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        std::fs::write(&path, label_project(&root, "", &[("a", "", "a1")])).unwrap();
        let daemon = connected_daemon("add-written", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let a = pid_of(&root, "a");
                let workers = [("a", "", "a2"), ("n", "", "n1")];
                std::fs::write(&path, label_project(&root, "", &workers)).unwrap();
                let same = serde_json::json!({ "worker": "path://./n" });
                let same = same.as_object().unwrap().clone();
                let same = [crate::edit::WorkerInput::Definition(same)];
                let add = daemon.add_configured(Some(&path), &same, "add-n".into());
                let add = add.await.unwrap();
                assert!(!add.is_failed(), "{add:?}");
                assert_eq!(label_of(&root, "n"), "n1", "{add:?}");
                assert_eq!(pid_of(&root, "a"), a, "the add restarted a: {add:?}");
                let up = daemon.up(Some(&path), None, "up".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert_eq!(label_of(&root, "a"), "a2", "{up:?}");
            })
            .await;
        daemon.shutdown().await;
    }

    /// `web` is stopped, and an edit by hand gives it a version whose package the registry does not
    /// serve: each operation that can start it says so, and none starts its previous version.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn no_operation_hides_a_package_that_cannot_be_fetched() {
        use futures::StreamExt;
        let cell = |operation: &'static str, required: bool| async move {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            let cache = tempfile::tempdir().unwrap();
            let calls = async {
                let (server, path, daemon, _) =
                    running_package_project(&root, &["web", "job", "y"]).await;
                let calls = async {
                    let down = daemon.down(Some(&path), Some("web"), "down".into()).await;
                    assert!(down.unwrap().changed);
                    let text = std::fs::read_to_string(&path).unwrap();
                    let edited = format!("\"0.3.0\"\n    required: {required}");
                    std::fs::write(&path, text.replacen("\"0.1.0\"", &edited, 1)).unwrap();
                    operate(&daemon, &path, operation, "0.3.0").await
                };
                let answer = crate::registry::TEST_REGISTRY
                    .scope(server.uri(), calls)
                    .await;
                let runs = crate::process::is_running(pid_of(&root, "web"));
                daemon.shutdown().await;
                let said = match &answer {
                    Err(error) => error.code() == "PACKAGE_DOWNLOAD_FAILED",
                    // It names only `job`, which runs what it asks for.
                    Ok(answer) if operation == "update job" => answer["changed"] == false,
                    Ok(answer) if required => {
                        answer["status"] == "failed"
                            && answer["error"]["code"] == "PACKAGE_DOWNLOAD_FAILED"
                    }
                    Ok(answer) => answer["not_required_failures"] == serde_json::json!(["web"]),
                };
                let wrong = !said || runs;
                wrong
                    .then(|| format!("`{operation}`, required {required}: runs {runs}, {answer:?}"))
            };
            let cache = cache.path().to_path_buf();
            Box::pin(crate::state::TEST_PACKAGE_CACHE.scope(cache, calls)).await
        };
        let cells = OPERATIONS
            .into_iter()
            .flat_map(|(operation, _)| [true, false].map(|required| cell(operation, required)));
        let cells = futures::stream::iter(cells).buffer_unordered(6);
        let wrong: Vec<String> = cells.filter_map(std::future::ready).collect().await;
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// An edit of a VM in the same `compose::up` that moves its adapter to another release: the VM
    /// restarts once, with the adapter, from the edited declaration.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_restarts_an_edited_vm_once_with_the_adapter_it_moved() {
        moves_the_adapter_into_range(async |_, path| {
            edit_text(path, "    environment: {", "    environment: {LABEL: v2, ");
        })
        .await;
    }

    /// An edit that adds a worker and makes a running one start after it: the new one starts first.
    /// The running one stops, and starts once what it now depends on runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_starts_a_new_dependency_before_the_worker_that_now_needs_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        std::fs::write(&path, label_project(&root, "", &[("a", "", "v1")])).unwrap();
        let daemon = connected_daemon("up-new-dependency", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let old = pid_of(&root, "a");

                let edited = label_project(&root, "", &[("a", "c", "v2"), ("c", "", "v1")]);
                std::fs::write(&path, edited).unwrap();
                let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert!(!crate::process::is_running(old), "the old a still runs");
                assert_eq!(label_of(&root, "a"), "v2");
                let started = |key: &str| {
                    std::fs::metadata(root.join(key).join("pid"))
                        .unwrap()
                        .modified()
                        .unwrap()
                };
                assert!(started("c") < started("a"), "a started before c");
            })
            .await;
        daemon.shutdown().await;
    }

    /// iii fx: an edit seals a running worker of a project with no sandbox adapter. The `up` that
    /// adds the adapter by itself also ends the unsealed run: it never reports the worker ready
    /// while the old process goes on.
    #[cfg(unix)]
    async fn ends_the_unsealed_run(name: &str, add_between: bool) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let server = crate::sandbox::tests::adapter_registry(&pid_adapter(&root)).await;
        let path = root.join("worker-compose.yaml");
        let open = label_project(&root, "", &[("a", "", "v1"), ("b", "", "v1")]);
        std::fs::write(&path, &open).unwrap();
        let daemon = connected_daemon(name, pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(server.uri(), async {
                    let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                    let (a, b) = (pid_of(&root, "a"), pid_of(&root, "b"));

                    let of_b = open.find("  b:\n").unwrap();
                    let sealed = format!(
                        "{}containers:\n  a:\n    worker: path://./a\n    \
                         runtime: {{base_image: python}}\n    fx: {{sealed: true}}\n    \
                         environment: {{PATH: '{}:/usr/bin:/bin'}}\n    \
                         scripts: {{build: iii call sandbox::build, run: iii call sandbox::start}}\n{}",
                        &open[..open.find("containers:\n").unwrap()],
                        vm_scripts(&root, "a").display(),
                        &open[of_b..]
                    );
                    assert_ne!(sealed, open);
                    std::fs::write(&path, sealed).unwrap();
                    if add_between {
                        change_another(&daemon, &path, "add").await;
                        assert_eq!(pid_of(&root, "a"), a, "the add restarted a");
                        assert!(crate::process::is_running(a), "the add stopped a");
                    }
                    // The stand-in adapter cannot seal, so `a` does not come up: what counts is
                    // that its unsealed run ended and that nobody reports it ready.
                    let up = daemon.up(Some(&path), None, "seal".into()).await.unwrap();
                    assert!(
                        !crate::process::is_running(a),
                        "a still runs unsealed: {up:?}"
                    );
                    let of_a = |up: &OpResult| {
                        up.containers
                            .iter()
                            .filter(|result| result.container == "a")
                            .map(|result| result.state)
                            .collect::<Vec<_>>()
                    };
                    assert!(
                        !of_a(&up).is_empty()
                            && !of_a(&up).contains(&crate::state::ChildStatus::Ready),
                        "{up:?}"
                    );
                    assert!(root.join("adapter.pids").exists(), "no adapter ran");
                    assert_eq!(pid_of(&root, "b"), b, "b restarted");
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(text.contains("sandbox-libkrun"), "{text}");
                }),
            )
            .await;
        daemon.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn up_ends_the_unsealed_run_of_a_worker_that_an_edit_seals() {
        ends_the_unsealed_run("up-seals", false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn up_ends_the_unsealed_run_of_a_worker_sealed_before_an_add() {
        ends_the_unsealed_run("up-seals-add", true).await;
    }

    /// A `sandbox-libkrun` release that writes its pid to `<root>/adapter.pids` and stays up.
    #[cfg(unix)]
    fn pid_adapter(root: &Path) -> Vec<u8> {
        archive_of(
            &format!("sandbox-libkrun{}", std::env::consts::EXE_SUFFIX),
            0o755,
            format!(
                "#!/bin/sh\necho $$ >> {}/adapter.pids\nexec sleep 60\n",
                root.display()
            )
            .as_bytes(),
        )
    }

    /// A file that lost only what Compose had written, such as one that git restored, is no edit:
    /// the VM worker and its adapter keep their processes.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_restarts_no_vm_whose_file_only_lost_its_vm_mode() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let server = crate::sandbox::tests::adapter_registry(&pid_adapter(&root)).await;
        crate::sandbox::tests::manifest(
            &root,
            "app",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        let bin = vm_scripts(&root, "app");
        let path = root.join("worker-compose.yaml");
        let text = format!(
            "startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  app:\n    worker: path://./app\n    environment: {{PATH: '{}:/usr/bin:/bin'}}\n",
            bin.display()
        );
        std::fs::write(&path, &text).unwrap();
        let daemon = connected_daemon("up-lost-vm-mode", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(server.uri(), async {
                    let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                    let app = pid_of(&root, "app");
                    let migrated = std::fs::read_to_string(&path).unwrap();
                    assert_ne!(migrated, text);
                    // Only what Compose wrote on `app` is gone: the adapter stays.
                    let adapter = &migrated[migrated.find("  sandbox-libkrun:\n").unwrap()..];
                    let restored = format!("{text}  # added by compose::add\n{adapter}");
                    // Then the block of the adapter too, as when git restores the whole file.
                    for (operation, restored) in [
                        ("again", &restored),
                        ("once-more", &restored),
                        ("whole", &text),
                    ] {
                        std::fs::write(&path, restored).unwrap();
                        let up = daemon
                            .up(Some(&path), None, operation.into())
                            .await
                            .unwrap();
                        assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                        let adapters = std::fs::read_to_string(root.join("adapter.pids")).unwrap();
                        assert_eq!(
                            adapters.lines().count(),
                            1,
                            "{operation}: adapter restarted"
                        );
                        assert_eq!(pid_of(&root, "app"), app, "app restarted: {up:?}");
                    }
                    assert_eq!(std::fs::read_to_string(&path).unwrap(), migrated);
                }),
            )
            .await;
        daemon.shutdown().await;
    }

    /// One `up` seals `a`, moves `x` to a VM too and replaces the running adapter, and is cancelled
    /// while `x` starts. The next `up` still ends the unsealed run of `a`.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_up_after_a_cancelled_one_ends_the_unsealed_run() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let archive = pid_adapter(&root);
        let server = crate::sandbox::tests::adapter_registry(&archive).await;
        let path = root.join("worker-compose.yaml");
        let adapter = "  # added by compose::add\n  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    version: \"0.3.1\"\n";
        let open = label_project(&root, "", &[("x", "", "v1"), ("a", "", "v1")]) + adapter;
        std::fs::write(&path, &open).unwrap();
        std::fs::write(
            crate::lockfile::lock_path(&path),
            format!(
                "version: 1\ncontainers:\n  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    requested: 0.3.1\n    resolved:\n      name: sandbox-libkrun\n      version: 0.3.1\n      type: binary\n      artifacts:\n        {}:\n          url: {}/artifact\n          sha256: \"{}\"\n",
                crate::registry::host_targets()[0],
                server.uri(),
                hex::encode(Sha256::digest(&archive))
            ),
        )
        .unwrap();
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(
            bin.join("iii"),
            format!("#!/bin/sh\nif [ \"$2\" = sandbox::build ]; then\ntouch {}/building\nsleep 30\nexit 1\nfi\necho $$ > pid\nexec sleep 60\n", root.display()),
        )
        .unwrap();
        std::fs::set_permissions(
            bin.join("iii"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let daemon = connected_daemon("up-after-cancel", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(server.uri(), async {
                    let project = daemon.project(&path).await.unwrap();
                    let up = project.up(None, "first".into()).await;
                    assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                    let a = pid_of(&root, "a");
                    let vm = |key: &str| format!(
                        "  {key}:\n    worker: path://./{key}\n    runtime: {{base_image: python}}\n    fx: {{sealed: {}}}\n    environment: {{PATH: '{}:/usr/bin:/bin'}}\n    scripts: {{build: iii call sandbox::build, run: iii call sandbox::start}}\n",
                        key == "a", bin.display());
                    std::fs::write(&path, format!("startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n{}{}{adapter}", vm("x"), vm("a"))).unwrap();
                    let (sender, receiver) = tokio::sync::watch::channel(false);
                    let up = daemon.up_until_shutdown(Some(&path), None, "seal".into(), crate::shutdown::ShutdownSignal::from_receiver(receiver), false);
                    let mut up = std::pin::pin!(up);
                    let building = root.join("building");
                    let early = tokio::select! {
                        early = &mut up => Some(early),
                        () = until_exists(&building) => None,
                    };
                    assert!(early.is_none(), "the up ended before the build: {early:?}");
                    sender.send(true).unwrap();
                    let _ = up.await;
                    assert!(building.exists(), "the build never started");
                    assert!(crate::process::is_running(a), "the cancel came too late");
                    // The next `up` of the same file. The build of x fails at once now.
                    std::fs::write(bin.join("iii"), "#!/bin/sh\nexit 1\n").unwrap();
                    let up = daemon.up(Some(&path), None, "next".into()).await.unwrap();
                    assert!(!crate::process::is_running(a), "a still runs unsealed: {up:?}");
                }),
            )
            .await;
        daemon.shutdown().await;
    }

    /// Waits for `path`, not longer than a minute.
    #[cfg(unix)]
    async fn until_exists(path: &Path) {
        for _ in 0..12_000 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// An edit makes `a` and `b` depend on a new worker, and is cancelled while the first of them
    /// stops. The other keeps running, and the next `up` applies the edit to both.
    #[cfg(unix)]
    async fn cancelled_during_a_stop(name: &str, by_add: bool) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let slow_stop = |text: String| {
            let trap = format!(
                "trap 'touch {}/stopping; sleep 2; exit' TERM; while :; do sleep 0.1; done",
                root.display()
            );
            text.replace("stop_timeout: 100ms", "stop_timeout: 10s")
                .replace("exec sleep 60", &trap)
        };
        let open = label_project(&root, "", &[("a", "", "v1"), ("b", "", "v1")]);
        std::fs::write(&path, slow_stop(open)).unwrap();
        let daemon = connected_daemon(name, pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let old = [pid_of(&root, "a"), pid_of(&root, "b")];
                let edited = label_project(
                    &root,
                    "",
                    &[("c", "", "v1"), ("a", "c", "v2"), ("b", "c", "v2")],
                );
                std::fs::write(&path, slow_stop(edited)).unwrap();
                let stopping = root.join("stopping");
                if by_add {
                    let project = daemon.loaded_project(&path).await.unwrap();
                    let client = iii_sdk::IIIClient::new("ws://127.0.0.1:1/ws");
                    let operation = crate::operation::OperationManager::new(&client)
                        .create(1)
                        .await;
                    let file = ComposeFile::load(&path).unwrap();
                    let restart = ["a".to_string(), "b".to_string()];
                    let add = project.reconcile_file(file, &restart, operation.id().to_string());
                    let cancel = async {
                        until_exists(&stopping).await;
                        operation.cancel();
                    };
                    let ((_, _, interrupted), ()) = tokio::join!(add, cancel);
                    assert!(interrupted);
                } else {
                    let (sender, receiver) = tokio::sync::watch::channel(false);
                    let signal = crate::shutdown::ShutdownSignal::from_receiver(receiver);
                    let up =
                        daemon.up_until_shutdown(Some(&path), None, "edit".into(), signal, false);
                    let cancel = async {
                        until_exists(&stopping).await;
                        sender.send(true).unwrap();
                    };
                    let (_, ()) = tokio::join!(up, cancel);
                }
                let running = old.map(crate::process::is_running);
                assert_eq!(
                    running.iter().filter(|runs| **runs).count(),
                    1,
                    "{running:?}"
                );
                let up = daemon.up(Some(&path), None, "next".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert_eq!(old.map(crate::process::is_running), [false, false]);
                assert_eq!([label_of(&root, "a"), label_of(&root, "b")], ["v2", "v2"]);
            })
            .await;
        daemon.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_up_cancelled_during_a_stop_keeps_the_next_worker_running() {
        cancelled_during_a_stop("up-cancelled-during-stop", false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_add_cancelled_during_a_stop_keeps_the_next_worker_running() {
        cancelled_during_a_stop("add-cancelled-during-stop", true).await;
    }

    /// The worker that an edit made depend on a new one stops, and the new one fails: the answer
    /// says that it stopped.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_says_that_a_worker_stopped_whose_new_dependency_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        std::fs::write(&path, label_project(&root, "", &[("a", "", "v1")])).unwrap();
        let daemon = connected_daemon("up-new-dependency-fails", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let old = pid_of(&root, "a");
                let edited = label_project(&root, "", &[("a", "c", "v2")])
                    + "  c: {worker: path://./c, required: true, restart: 'no', scripts: {run: exit 3}}\n";
                std::fs::create_dir_all(root.join("c")).unwrap();
                std::fs::write(&path, edited).unwrap();
                let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Failed, "{up:?}");
                assert!(!crate::process::is_running(old), "the old a still runs");
                let a = up.containers.iter().find(|result| result.container == "a");
                assert!(
                    a.is_some_and(|a| a.changed && a.state == crate::state::ChildStatus::Stopped),
                    "{up:?}"
                );
            })
            .await;
        daemon.shutdown().await;
    }

    /// An edit makes a worker that does not run depend on a new one, and the new one fails: the
    /// answer reports no change of the first.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_edit_does_not_say_that_it_stopped_a_worker_that_did_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        std::fs::write(&path, label_project(&root, "", &[("a", "", "v1")])).unwrap();
        let daemon = connected_daemon("edit-of-a-stopped-one", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let down = daemon.down(Some(&path), Some("a"), "down".into()).await;
                assert_eq!(down.unwrap().status, OpStatus::Ok);
                let edited = label_project(&root, "", &[("a", "c", "v2")])
                    + "  c: {worker: path://./c, required: true, restart: 'no', scripts: {run: exit 3}}\n";
                std::fs::create_dir_all(root.join("c")).unwrap();
                std::fs::write(&path, edited).unwrap();
                let project = daemon.loaded_project(&path).await.unwrap();
                let file = ComposeFile::load(&path).unwrap();
                let (mut parts, up, _) = project
                    .reconcile_file(file, &["a".to_string()], "edit".into())
                    .await;
                assert_eq!(up.status, OpStatus::Failed, "{up:?}");
                parts.push(up);
                let mut of_a = parts
                    .iter()
                    .flat_map(|part| &part.containers)
                    .filter(|result| result.container == "a");
                assert!(!of_a.any(|a| a.changed), "{parts:?}");
            })
            .await;
        daemon.shutdown().await;
    }

    /// A file that does not load, and a change that is the whole project's, are refused
    /// before anything stops: every worker keeps its process and Compose keeps the file it held.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_refuses_an_edit_it_cannot_apply_before_it_stops_anything() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let valid = label_project(&root, "", &[("a", "", "v1"), ("b", "a", "v1")]);
        std::fs::write(&path, &valid).unwrap();
        let daemon = connected_daemon("up-refuses-edit", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let pids = || (pid_of(&root, "a"), pid_of(&root, "b"));
                let before = pids();
                let project = daemon.loaded_project(&path).await.unwrap();
                let held = || async {
                    project.held_file().await.containers["a"]
                        .environment
                        .clone()
                };

                // a changes, but b names a worker the file does not declare.
                let unknown = label_project(&root, "", &[("a", "", "v2"), ("b", "missing", "v1")]);
                // Not YAML.
                let broken = format!("{}\n  : [\n", label_project(&root, "", &[("a", "", "v2")]));
                // The project namespace moves.
                let moved = label_project(
                    &root,
                    "namespace: other\n",
                    &[("a", "", "v2"), ("b", "a", "v1")],
                );
                for (text, code) in [
                    (unknown, "UNKNOWN_DEPENDENCY"),
                    (broken, "INVALID_COMPOSE_FILE"),
                    (moved, "PROJECT_RESTART_REQUIRED"),
                ] {
                    std::fs::write(&path, &text).unwrap();
                    let error = daemon
                        .up(Some(&path), None, "edit".into())
                        .await
                        .expect_err("the edit was applied");
                    assert_eq!(error.code(), code, "{error}");
                    if code == "PROJECT_RESTART_REQUIRED" {
                        assert!(error.to_string().contains("compose::restart"), "{error}");
                    }
                    assert_eq!(pids(), before, "a worker stopped");
                    assert!(crate::process::is_running(before.0));
                    assert!(crate::process::is_running(before.1));
                    assert_eq!(held().await["LABEL"], "v1");
                }
            })
            .await;
        daemon.shutdown().await;
    }

    /// `compose::up` starts a worker that is new in the file, and removes one the file no
    /// longer declares, as `compose::remove` does. A worker that did not change keeps running.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_starts_a_new_worker_and_removes_one_the_file_no_longer_declares() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        std::fs::write(
            &path,
            label_project(&root, "", &[("a", "", "v1"), ("b", "a", "v1")]),
        )
        .unwrap();
        let daemon = connected_daemon("up-adds-removes", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                let (a, b) = (pid_of(&root, "a"), pid_of(&root, "b"));

                std::fs::write(
                    &path,
                    label_project(&root, "", &[("a", "", "v1"), ("c", "a", "v1")]),
                )
                .unwrap();
                let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                assert_eq!(pid_of(&root, "a"), a, "a restarted");
                assert!(!crate::process::is_running(b), "the removed b still runs");
                assert!(
                    crate::process::is_running(pid_of(&root, "c")),
                    "c did not start"
                );
                let project = daemon.loaded_project(&path).await.unwrap();
                let listed: Vec<String> = project
                    .status()
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|status| status.container)
                    .collect();
                assert_eq!(listed, ["a", "c"]);
            })
            .await;
        daemon.shutdown().await;
    }

    /// A required worker whose restart fails fails the `up`, and a new worker that starts
    /// after it does not start, as after the required failure of any `up`.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_starts_nothing_after_a_required_worker_whose_restart_failed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("worker-compose.yaml");
        let head = "required_default: true\n";
        std::fs::write(&path, label_project(&root, head, &[("a", "", "v1")])).unwrap();
        let daemon = connected_daemon("up-required-restart", pid_engine(&root).await).await;
        let cache = tempfile::tempdir().unwrap();
        crate::state::TEST_PACKAGE_CACHE
            .scope(cache.path().to_path_buf(), async {
                let up = daemon.up(Some(&path), None, "first".into()).await.unwrap();
                assert_eq!(up.status, OpStatus::Ok, "{up:?}");
                std::fs::create_dir_all(root.join("b")).unwrap();
                std::fs::write(
                    &path,
                    format!(
                        "{head}startup_timeout: 5s\nstop_timeout: 100ms\ncontainers:\n  \
                         a: {{worker: path://./a, restart: 'no', scripts: {{run: exit 3}}}}\n  \
                         b: {{worker: path://./b, start_after: [a], scripts: {{run: echo $$$$ > \
                         {root}/b/pid; exec sleep 60}}}}\n",
                        root = root.display()
                    ),
                )
                .unwrap();

                let up = daemon.up(Some(&path), None, "edit".into()).await.unwrap();

                assert_eq!(up.status, OpStatus::Failed, "{up:?}");
                assert!(!root.join("b/pid").exists(), "b started: {up:?}");
            })
            .await;
        daemon.shutdown().await;
    }

    fn daemon(name: &str) -> Arc<Daemon> {
        Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("{name}-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        )
    }

    /// Spec 7.3: `compose::validate`, `compose::status` and `compose::down` never edit the file,
    /// and `validate` names the migration that is due.
    #[tokio::test]
    async fn read_only_paths_and_down_leave_a_026_file_as_it_is() {
        let text = "containers:\n  vm:\n    worker: path://./vm\n";
        let (_dir, path) = vm_project(text);
        let daemon = daemon("read-only");

        let report = daemon.validate(Some(&path)).await.unwrap();
        daemon.status(Some(&path)).await.unwrap();
        daemon.down(Some(&path), None, "down".into()).await.unwrap();

        assert_eq!(
            report.warnings,
            ["migration due: vm; the next up rewrites them"]
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(!crate::lockfile::lock_path(&path).exists());
        daemon.shutdown().await;
    }

    /// Spec 7.1: `compose::add` of a `path://` worker whose manifest sets `runtime.base_image`
    /// writes `start_after` and both `scripts`, beside the generated adapter.
    #[cfg(unix)]
    #[tokio::test]
    async fn add_writes_the_explicit_vm_mode_of_a_base_image_worker() {
        let server = crate::sandbox::tests::adapter_registry(&adapter_archive()).await;
        let (dir, path) = vm_project(
            "containers:\n  api:\n    worker: path://./api\n    scripts: { run: exit 0 }\n",
        );
        std::fs::create_dir(dir.path().join("api")).unwrap();
        let daemon = daemon("add-explicit");
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::registry::TEST_REGISTRY.scope(
                server.uri(),
                daemon.add(Some(&path), &["./vm".to_string()], "add".into()),
            ),
        )
        .await;

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(
                "  vm:\n    worker: path://./vm\n    start_after: [sandbox-libkrun]\n    scripts:\n      build: iii call sandbox::build worker=vm\n      run: iii call sandbox::start worker=vm\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("  # added by compose::add\n  sandbox-libkrun:\n"),
            "{text}"
        );
        assert!(
            text.starts_with(
                "containers:\n  api:\n    worker: path://./api\n    scripts: { run: exit 0 }\n"
            ),
            "{text}"
        );
        daemon.shutdown().await;
    }

    /// Spec 7.4: `compose::build` builds a named container or every one that declares a build,
    /// skips `""`, restarts nothing, and stops at `compose::cancel` or `down`.
    #[cfg(unix)]
    #[tokio::test]
    async fn compose_build_runs_the_builds_and_stops_at_cancel_or_down() {
        let dir = tempfile::tempdir().unwrap();
        for worker in ["api", "skip", "none", "slow"] {
            std::fs::create_dir(dir.path().join(worker)).unwrap();
        }
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  api: {worker: path://./api, scripts: {build: 'echo built > out', run: x}}\n  skip: {worker: path://./skip, scripts: {build: '', run: x}}\n  none: {worker: path://./none, scripts: {run: x}}\n  slow: {worker: path://./slow, scripts: {build: 'touch started; sleep 30', run: x}}\n",
        )
        .unwrap();
        let daemon = daemon("compose-build");
        let statuses = |results: Vec<crate::lifecycle::BuildResult>| {
            results
                .into_iter()
                .map(|result| (result.worker, result.status))
                .collect::<Vec<_>>()
        };
        use crate::lifecycle::BuildStatus::{Built, Skipped};

        let built = daemon
            .build(Some(&path), Some("api"), "one".into())
            .await
            .unwrap();
        assert!(!built.cancelled);
        assert_eq!(statuses(built.results), [("api".to_string(), Built)]);
        assert!(dir.path().join("api/out").exists());
        assert!(dir.path().join(".iii/build/api/build.json").exists());
        let skipped = daemon
            .build(Some(&path), Some("skip"), "skip".into())
            .await
            .unwrap();
        assert_eq!(statuses(skipped.results), [("skip".to_string(), Skipped)]);
        assert_eq!(
            daemon.build_targets(Some(&path), None).await.unwrap(),
            ["api", "skip", "slow"]
        );

        // The whole project, in the background: `down` stops it.
        let background = |operation: &'static str, worker: Option<&'static str>| {
            let (daemon, path) = (Arc::clone(&daemon), path.clone());
            tokio::spawn(async move { daemon.build(Some(&path), worker, operation.into()).await })
        };
        let started = dir.path().join("slow/started");
        /// Waits for `slow/started`, at most 30 s: `false` when the build ended without it.
        async fn wait_started<T>(
            started: &std::path::Path,
            task: &tokio::task::JoinHandle<T>,
        ) -> bool {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !started.exists() {
                if task.is_finished() {
                    return false;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the build did not write slow/started within 30s"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            true
        }
        let task = background("all", None);
        if !wait_started(&started, &task).await {
            panic!(
                "the build ended before writing slow/started: {:?}",
                task.await
            );
        }
        let began = std::time::Instant::now();
        daemon.down(Some(&path), None, "down".into()).await.unwrap();
        let run = task.await.unwrap().unwrap();
        assert!(run.cancelled, "{run:?}");
        assert!(began.elapsed() < std::time::Duration::from_secs(15));

        // `compose::cancel` of its operation.
        std::fs::remove_file(&started).unwrap();
        let operation = daemon
            .operations
            .create_with_id("cancelled".into(), 1)
            .await
            .unwrap();
        let task = background("cancelled", Some("slow"));
        if !wait_started(&started, &task).await {
            panic!(
                "the build ended before writing slow/started: {:?}",
                task.await
            );
        }
        let began = std::time::Instant::now();
        operation.cancel();
        let run = task.await.unwrap().unwrap();
        assert!(run.cancelled, "{run:?}");
        assert_eq!(
            run.results[0].error.as_ref().unwrap().code,
            "OPERATION_CANCELLED"
        );
        assert!(began.elapsed() < std::time::Duration::from_secs(15));
        daemon.shutdown().await;
    }

    /// A `sandbox-libkrun` release whose binary exits at once.
    fn adapter_archive() -> Vec<u8> {
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        let script = b"#!/bin/sh\nexit 0\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(script.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive
            .append_data(
                &mut header,
                format!("sandbox-libkrun{}", std::env::consts::EXE_SUFFIX),
                &script[..],
            )
            .unwrap();
        archive.into_inner().unwrap().finish().unwrap()
    }

    /// Spec 11: `up` writes the adapter a VM needs, locks and installs it, and
    /// the project loaded before that edit holds it with the VM wired after it.
    #[cfg(unix)]
    #[tokio::test]
    async fn up_writes_installs_and_wires_the_adapter_a_vm_needs() {
        let server = crate::sandbox::tests::adapter_registry(&adapter_archive()).await;
        let (_dir, path) = vm_project("containers:\n  vm:\n    worker: path://./vm\n");
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("up-adapter-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        // Whatever the start's outcome: no engine is listening.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            crate::registry::TEST_REGISTRY
                .scope(server.uri(), daemon.up(Some(&path), None, "up".into())),
        )
        .await;

        let text = std::fs::read_to_string(&path).unwrap();
        let compose = ComposeFile::parse(&text, &path).unwrap();
        assert_eq!(
            compose.containers["sandbox-libkrun"].version.as_deref(),
            Some("0.5.0"),
            "{text}"
        );
        assert!(crate::edit::is_generated_container(&text, "sandbox-libkrun").unwrap());
        let lock: serde_yaml::Value = serde_yaml::from_str(
            &std::fs::read_to_string(crate::lockfile::lock_path(&path)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            lock["containers"]["sandbox-libkrun"]["resolved"]["version"].as_str(),
            Some("0.5.0"),
            "{lock:?}"
        );
        let held = daemon.project(&path).await.unwrap().held_file().await;
        assert!(held.containers.contains_key("sandbox-libkrun"));
        assert_eq!(held.containers["vm"].start_after, ["sandbox-libkrun"]);
        daemon.shutdown().await;
    }

    /// `build` runs outside the daemon's mutation lock: a file saved while it
    /// prepared is refused, never overwritten from build's snapshot.
    #[cfg(unix)]
    #[tokio::test]
    async fn build_does_not_overwrite_an_edit_made_while_it_prepared() {
        use sha2::Digest;
        use wiremock::{Mock, ResponseTemplate, matchers};

        let archive = adapter_archive();
        let server = crate::sandbox::tests::adapter_registry(&archive).await;
        let (_dir, path) = vm_project("containers:\n  vm:\n    worker: path://./vm\n");
        let saved = "containers:\n  vm:\n    worker: path://./vm\n    env: {SAVED: '1'}\n";
        let (target, uri) = (path.clone(), server.uri());
        let digest = hex::encode(sha2::Sha256::digest(&archive));
        // The operator saves the file while build resolves the adapter.
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .respond_with(move |_: &wiremock::Request| {
                std::fs::write(&target, saved).unwrap();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "graph": [{
                        "name": "sandbox-libkrun",
                        "version": "0.5.0",
                        "type": "binary",
                        "binaries": { (crate::registry::host_targets()[0]): {
                            "sha256": digest,
                            "url": format!("{uri}/artifact"),
                        }},
                    }]
                }))
            })
            .with_priority(1)
            .mount(&server)
            .await;

        let error = crate::registry::TEST_REGISTRY
            .scope(server.uri(), crate::build::build(&path))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "BUILD_PLAN_STALE");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    }

    /// A `--frozen` build writes nothing, so a file saved while it downloads
    /// is kept and the build still succeeds.
    #[tokio::test]
    async fn a_frozen_build_keeps_an_edit_made_while_it_downloaded() {
        use crate::state::TEST_PACKAGE_CACHE;
        use wiremock::{Mock, ResponseTemplate, matchers};

        let archive = adapter_archive();
        let server = crate::sandbox::tests::adapter_registry(&archive).await;
        // Written in the explicit VM mode, as the build's own migration leaves it.
        let (_dir, path) = vm_project(
            "containers:\n  vm:\n    worker: path://./vm\n    start_after: [sandbox-libkrun]\n    scripts: {build: iii call sandbox::build, run: iii call sandbox::start}\n  # added by compose::add\n  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    version: \"0.5.0\"\n",
        );
        // Two private caches: the frozen build starts cold, so it downloads.
        let (warm, cold) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        TEST_PACKAGE_CACHE
            .scope(
                warm.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(server.uri(), crate::build::build(&path)),
            )
            .await
            .unwrap();
        let saved = format!("{}# saved\n", std::fs::read_to_string(&path).unwrap());
        let (target, edit) = (path.clone(), saved.clone());
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact"))
            .respond_with(move |_: &wiremock::Request| {
                std::fs::write(&target, &edit).unwrap();
                ResponseTemplate::new(200).set_body_bytes(archive.clone())
            })
            .with_priority(1)
            .mount(&server)
            .await;

        TEST_PACKAGE_CACHE
            .scope(cold.path().to_path_buf(), crate::build::build_frozen(&path))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
    }

    /// A `--frozen` build fills `.iii/workers/` from the lock it read: a lock that came to resolve
    /// another artifact while it downloaded is kept, and the build fails with `BUILD_PLAN_STALE`
    /// before it fills anything.
    #[tokio::test]
    async fn a_frozen_build_refuses_a_lock_changed_while_it_downloaded() {
        use crate::state::TEST_PACKAGE_CACHE;
        use sha2::{Digest, Sha256};
        use wiremock::{Mock, ResponseTemplate, matchers};

        let archive = adapter_archive();
        let server = crate::sandbox::tests::adapter_registry(&archive).await;
        let (dir, path) = vm_project(
            "containers:\n  vm:\n    worker: path://./vm\n    start_after: [sandbox-libkrun]\n    scripts: {build: iii call sandbox::build, run: iii call sandbox::start}\n  # added by compose::add\n  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    version: \"0.5.0\"\n",
        );
        let (warm, cold) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        TEST_PACKAGE_CACHE
            .scope(
                warm.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(server.uri(), crate::build::build(&path)),
            )
            .await
            .unwrap();
        // The daemon locks the adapter to another artifact meanwhile: same version, new digest.
        let lock = crate::lockfile::lock_path(&path);
        let locked = std::fs::read_to_string(&lock).unwrap();
        let digest = hex::encode(Sha256::digest(&archive));
        assert!(locked.contains(&digest), "{locked}");
        let saved = locked.replace(&digest, &hex::encode(Sha256::digest(b"another build")));
        let (target, edit) = (lock.clone(), saved.clone());
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact"))
            .respond_with(move |_: &wiremock::Request| {
                std::fs::write(&target, &edit).unwrap();
                ResponseTemplate::new(200).set_body_bytes(archive.clone())
            })
            .with_priority(1)
            .mount(&server)
            .await;
        let workers = dir.path().join(".iii/workers");
        let before = std::fs::read_to_string(workers.join(".packages.json")).ok();
        assert!(before.is_some(), "the first build copied no package");

        let error = TEST_PACKAGE_CACHE
            .scope(cold.path().to_path_buf(), crate::build::build_frozen(&path))
            .await
            .unwrap_err();

        assert_eq!(error.code(), "BUILD_PLAN_STALE");
        // The late check names what changed: the lock, not the file.
        assert!(error.to_string().contains("worker-compose.lock"), "{error}");
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), saved);
        assert_eq!(
            std::fs::read_to_string(workers.join(".packages.json")).ok(),
            before
        );
    }

    #[test]
    fn batch_removal_text_is_valid_when_aliases_are_not_lifecycle_edges() {
        let text = "containers:\n  zdb: &db {worker: path://./db}\n  api: {worker: path://./api, config_override: *db}\n  queue: {worker: path://./queue}\n";
        let file = ComposeFile::parse(text, Path::new("/tmp/worker-compose.yaml")).unwrap();
        for request in [["zdb", "api"], ["api", "zdb"]] {
            let requested = request.into_iter().collect::<BTreeSet<_>>();
            let order = removal_order(&file, &requested).unwrap();
            let keys = order.iter().map(String::as_str).collect::<Vec<_>>();
            let edited = crate::edit::remove_containers(text, &keys).unwrap();
            assert_eq!(edited, "containers:\n  queue: {worker: path://./queue}\n");
            ComposeFile::parse(&edited, Path::new("/tmp/worker-compose.yaml")).unwrap();
        }
        assert!(crate::edit::remove_container(text, "zdb").is_err());
    }

    /// The generated adapter is appended after the VMs, with no edge in the
    /// file: removed together, the VM still goes first, so its destroy never
    /// restarts the adapter this same removal stopped.
    #[test]
    fn a_vm_is_removed_before_the_adapter_it_boots_through() {
        let adapter = crate::edit::parse_worker("sandbox-libkrun@0.5.0").unwrap();
        let crate::edit::Outcome::Added(text) = crate::edit::upsert_container(
            "containers:\n  vm:\n    worker: path://./vm\n",
            &adapter,
        )
        .unwrap() else {
            panic!("the adapter is new");
        };
        let text = text.replace(
            "    worker: path://./vm\n",
            "    worker: path://./vm\n    start_after: [sandbox-libkrun]\n",
        );
        let (_dir, path) = vm_project(&text);
        let compose = ComposeFile::parse(&text, &path).unwrap();
        let requested = BTreeSet::from(["vm", "sandbox-libkrun"]);
        assert_eq!(
            removal_order(&compose, &requested).unwrap(),
            ["vm", "sandbox-libkrun"]
        );
    }

    #[test]
    fn update_all_leaves_the_generated_adapter_to_the_sandbox_step() {
        let adapter = crate::edit::parse_worker("sandbox-libkrun@0.5.0").unwrap();
        let crate::edit::Outcome::Added(text) = crate::edit::upsert_container(
            "containers:\n  vm:\n    worker: path://./vm\n",
            &adapter,
        )
        .unwrap() else {
            panic!("the adapter is new");
        };
        let (_dir, path) = vm_project(&text);
        let compose = ComposeFile::parse(&text, &path).unwrap();
        let generated = generated_dependencies(&text, &compose, &BTreeMap::new()).unwrap();
        assert!(generated.contains("sandbox-libkrun"));
        let asked = workers_to_update(&compose, &[], &generated, &BTreeMap::new()).unwrap();
        assert!(
            asked.iter().all(|worker| worker.key != "sandbox-libkrun"),
            "{asked:?}"
        );
    }

    /// The SANDBOX_CONFIG_MOVED replacement is an operator's adapter: update-all
    /// keeps it within the contract major, never past it to `latest`.
    #[test]
    fn update_all_keeps_an_operator_adapter_within_the_contract_major() {
        let compose = ComposeFile::parse(
            "containers:\n  sb: {worker: package://sandbox-libkrun, version: '^0.5'}\n  app: {worker: package://app, version: 1.0.0}\n",
            Path::new("worker-compose.yaml"),
        )
        .unwrap();
        let asked = workers_to_update(&compose, &[], &BTreeSet::new(), &BTreeMap::new()).unwrap();
        let versions: BTreeMap<&str, Option<&str>> = asked
            .iter()
            .map(|worker| match &worker.source {
                crate::edit::Source::Package { version, .. } => {
                    (worker.key.as_str(), version.as_deref())
                }
                crate::edit::Source::Path { .. } => panic!("{worker:?}"),
            })
            .collect();
        assert_eq!(
            versions,
            BTreeMap::from([("app", Some("latest")), ("sb", Some("^0.5"))])
        );
    }

    // Poll the real operation to the metadata transaction, not its later restart.
    // No polling timer: file inspection is coupled to progress of that same future.
    async fn until_adapter_committed(
        path: &Path,
        operation: impl std::future::Future<Output = Result<MutationOutcome>>,
    ) -> std::result::Result<std::result::Result<(), String>, tokio::time::error::Elapsed> {
        let mut operation = Box::pin(operation);
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            futures::future::poll_fn(|cx| {
                let progress = std::future::Future::poll(operation.as_mut(), cx);
                let written = std::fs::read_to_string(path).ok();
                let locked = std::fs::read_to_string(crate::lockfile::lock_path(path)).ok();
                let committed = written
                    .as_deref()
                    .and_then(|text| ComposeFile::parse(text, path).ok())
                    .is_some_and(|file| {
                        file.containers
                            .get("sandbox-libkrun")
                            .is_some_and(|container| container.version.as_deref() == Some("0.5.0"))
                    })
                    && locked
                        .as_deref()
                        .and_then(|text| serde_yaml::from_str::<serde_yaml::Value>(text).ok())
                        .is_some_and(|lock| {
                            lock["containers"]["sandbox-libkrun"]["resolved"]["version"].as_str()
                                == Some("0.5.0")
                        });
                if committed {
                    return std::task::Poll::Ready(Ok(()));
                }
                match progress {
                    std::task::Poll::Ready(result) => std::task::Poll::Ready(Err(format!(
                        "operation ended before metadata commit: {result:?}"
                    ))),
                    std::task::Poll::Pending => std::task::Poll::Pending,
                }
            }),
        )
        .await
    }

    #[tokio::test]
    async fn adapter_commit_oracle_rejects_an_operation_ending_with_only_yaml_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  sandbox-libkrun: {worker: package://sandbox-libkrun, version: 0.5.0}\n",
        )
        .unwrap();
        let ended = std::future::ready(Err(ComposeError::OperationCancelled {
            operation_id: "test".into(),
        }));
        let result = until_adapter_committed(&path, ended).await.unwrap();
        assert!(result.unwrap_err().contains("before metadata commit"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn update_check_ignores_a_temporary_adapter_selector() {
        let server = crate::sandbox::tests::adapter_registry(&adapter_archive()).await;
        let text = "containers:\n  vm:\n    worker: path://./vm\n    start_after: [sandbox-libkrun]\n    scripts: {build: iii call sandbox::build, run: iii call sandbox::start}\n  # added by compose::add\n  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    version: \"0.5.0\"\n";
        let (_dir, path) = vm_project(text);
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("check-adapter-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        // Both latest and the adapter range resolve to the release already in the file.
        let cache = tempfile::tempdir().unwrap();
        let (plan, outcome) = crate::registry::TEST_REGISTRY
            .scope(server.uri(), async {
                let mut compose = ComposeFile::parse(text, &path).unwrap();
                crate::lockfile::prepare_metadata(&mut compose, &BTreeSet::new())
                    .await
                    .unwrap()
                    .write_if_changed()
                    .unwrap();
                let workers = ["sandbox-libkrun@latest".into()];
                let plan = daemon.update_check(Some(&path), &workers).await.unwrap();
                let lock = crate::lockfile::lock_path(&path);
                let before = std::fs::read(&lock).unwrap();
                let outcome = crate::state::TEST_PACKAGE_CACHE
                    .scope(
                        cache.path().to_path_buf(),
                        daemon.update(Some(&path), &workers, "adapter-update".into()),
                    )
                    .await
                    .unwrap();
                assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
                assert_eq!(std::fs::read(lock).unwrap(), before);
                (plan, outcome)
            })
            .await;
        daemon.shutdown().await;
        assert!(!plan.file_changed, "{plan:?}");
        assert!(!plan.lock_changed && !plan.changed, "{plan:?}");
        assert_eq!(outcome.status, OpStatus::Ok, "{outcome:?}");
        assert!(!outcome.changed(), "{outcome:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn update_all_refreshes_a_generated_adapter_that_is_the_only_package() {
        let server = crate::sandbox::tests::adapter_registry(&adapter_archive()).await;

        let adapter = crate::edit::parse_worker("sandbox-libkrun@0.2.0").unwrap();
        let crate::edit::Outcome::Added(text) = crate::edit::upsert_container(
            "containers:\n  vm:\n    worker: path://./vm\n",
            &adapter,
        )
        .unwrap() else {
            panic!("the adapter is new");
        };
        let (_dir, path) = vm_project(&text);
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("update-adapter-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        // This test owns the metadata transaction, not a restart against an absent
        // engine. Inspect the commit after each poll of the real update, without
        // sleeps or a timeout-as-success oracle. Persisting both files never yields.
        let cache = tempfile::tempdir().unwrap();
        let committed = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
            crate::state::TEST_PACKAGE_CACHE.scope(cache.path().to_path_buf(), async {
                let update = crate::registry::TEST_REGISTRY.scope(
                    server.uri(),
                    daemon.update(Some(&path), &[], "update".into()),
                );
                until_adapter_committed(&path, update).await
                // `update` (and its mutation guard) is dropped before shutdown below.
            }),
        ))
        .await;
        daemon.shutdown().await;
        committed
            .expect("update panicked before metadata commit")
            .expect("adapter metadata commit exceeded its deadline")
            .expect("adapter metadata commit failed");
        let text = std::fs::read_to_string(&path).unwrap();
        let compose = ComposeFile::parse(&text, &path).unwrap();
        assert_eq!(
            compose.containers["sandbox-libkrun"].version.as_deref(),
            Some("0.5.0"),
            "{text}"
        );
        assert!(crate::edit::is_generated_container(&text, "sandbox-libkrun").unwrap());
        let requests = server.received_requests().await.unwrap();
        let selectors: Vec<String> = requests
            .iter()
            .filter(|r| r.method == "POST")
            .map(|r| {
                serde_json::from_slice::<serde_json::Value>(&r.body).unwrap()["version"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert!(selectors.iter().any(|s| s == "0.2.0"), "{selectors:?}");
        assert!(
            selectors.iter().any(|s| s == crate::sandbox::ADAPTER_RANGE),
            "{selectors:?}"
        );
    }

    #[tokio::test]
    async fn a_host_without_an_adapter_build_fails_unsupported_platform() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .respond_with(
                ResponseTemplate::new(422).set_body_json(serde_json::json!({ "error": {
                    "code": "unsupported_platform",
                    "message": "Worker 'sandbox-libkrun' does not support this platform.",
                    "available": ["riscv64gc-unknown-linux-gnu"],
                }})),
            )
            .mount(&server)
            .await;
        let text = "containers:\n  vm:\n    worker: path://./vm\n";
        let (_dir, path) = vm_project(text);
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("unsupported-adapter-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let error = crate::registry::TEST_REGISTRY
            .scope(
                server.uri(),
                daemon.up(Some(&path), None, "unsupported".into()),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "UNSUPPORTED_PLATFORM");
        assert!(error.to_string().contains("sandbox-libkrun"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        daemon.shutdown().await;
    }

    #[tokio::test]
    async fn compose_add_iii_sandbox_keeps_the_adapter_without_a_vm() {
        let server = crate::sandbox::tests::adapter_registry(&adapter_archive()).await;

        // An empty `containers:` is not a project, so one container that is no VM.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("api")).unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  api:\n    worker: path://./api\n    scripts: { run: exit 0 }\n",
        )
        .unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("add-iii-sandbox-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        // Whatever the start's outcome: no engine is listening.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            crate::registry::TEST_REGISTRY.scope(
                server.uri(),
                daemon.add(Some(&path), &["iii-sandbox".into()], "add".into()),
            ),
        )
        .await;
        let text = std::fs::read_to_string(&path).unwrap();
        let compose = ComposeFile::parse(&text, &path).unwrap();
        assert_eq!(
            compose.containers["sandbox-libkrun"].version.as_deref(),
            Some("0.5.0"),
            "{text}"
        );
        assert!(crate::edit::is_generated_container(&text, "sandbox-libkrun").unwrap());
        daemon.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn add_router_pins_the_bound_graph_selection_without_an_exact_lookup() {
        use sha2::{Digest, Sha256};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let server = MockServer::start().await;
        let archive = adapter_archive();
        let digest = hex::encode(Sha256::digest(&archive));
        Mock::given(matchers::method("POST")).and(matchers::path("/resolve"))
            .and(matchers::body_partial_json(serde_json::json!({"worker":"sandbox-libkrun","version":crate::sandbox::ADAPTER_RANGE})))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "root":{"schema":1,"requested":{"worker":"sandbox-libkrun","version":crate::sandbox::ADAPTER_RANGE},"name":"sandbox-libkrun","version":"0.5.0"},
                "graph":[{"name":"sandbox-libkrun","version":"0.5.0","type":"binary",
                    "binaries":{(crate::registry::host_targets()[0]):{"url":format!("{}/artifact",server.uri()),"sha256":digest}}}],"edges":[]
            }))).expect(1).mount(&server).await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .and(matchers::body_partial_json(
                serde_json::json!({"version":"0.5.0"}),
            ))
            .respond_with(ResponseTemplate::new(422))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  local: {worker: path://., scripts: {run: exit 0}}\n",
        )
        .unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("bound-router-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let committed = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
            crate::state::TEST_PACKAGE_CACHE.scope(
                cache.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(server.uri(), async {
                    until_adapter_committed(
                        &path,
                        daemon.add(Some(&path), &["iii-sandbox".into()], "bound-add".into()),
                    )
                    .await
                }),
            ),
        ))
        .await;
        daemon.shutdown().await;
        committed
            .expect("add panicked")
            .expect("no adapter commit before deadline")
            .expect("add failed before commit");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut file = ComposeFile::parse(&text, &path).unwrap();
        crate::lockfile::attach(&mut file).unwrap();
        assert_eq!(
            file.containers["sandbox-libkrun"].version.as_deref(),
            Some("0.5.0")
        );
        assert!(
            file.containers["sandbox-libkrun"]
                .resolved_package
                .as_ref()
                .unwrap()
                .artifacts
                .values()
                .all(|a| a.sha256 == digest)
        );
        assert!(crate::edit::is_generated_container(&text, "sandbox-libkrun").unwrap());
        server.verify().await;
    }

    /// `compose::add kanban@latest` writes `version: latest` and locks the release it resolved
    /// to, and its operation gets the download's bytes: `0` of the length first, all of it last.
    #[cfg(unix)]
    #[tokio::test]
    async fn add_at_latest_keeps_the_tag_and_reports_the_download() {
        use sha2::{Digest, Sha256};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
        let archive = archive_of("worker", 0o755, b"#!/bin/sh\nexec sleep 30\n");
        let length = archive.len() as u64;
        let server = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/resolve"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "graph": [{
                    "name": "kanban", "version": "0.4.2", "type": "binary",
                    "binaries": { (crate::registry::host_targets()[0]): {
                        "url": format!("{}/artifact", server.uri()),
                        "sha256": hex::encode(Sha256::digest(&archive)),
                    }},
                }],
                "edges": [],
            })))
            .mount(&server)
            .await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(archive))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(
            &path,
            "containers:\n  local: {worker: path://., scripts: {run: exit 0}}\n",
        )
        .unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            format!("add-latest-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        let operation = daemon.operations.create(1).await;
        let mut events = operation.subscribe();

        let written = crate::state::TEST_PACKAGE_CACHE
            .scope(
                cache.path().to_path_buf(),
                crate::registry::TEST_REGISTRY.scope(
                    server.uri(),
                    until_written(
                        &path,
                        daemon.add(
                            Some(&path),
                            &["kanban@latest".to_string()],
                            operation.id().to_string(),
                        ),
                    ),
                ),
            )
            .await;
        let mut downloads = Vec::new();
        while let Ok(Some(delivery)) =
            tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await
        {
            if let crate::operation::Delivery::Event(event) = delivery
                && event.phase == crate::operation::DOWNLOADING_PHASE
            {
                downloads.push(event);
            }
        }
        daemon.shutdown().await;

        assert!(written, "the add never wrote the file");
        let mut file = ComposeFile::load(&path).unwrap();
        assert_eq!(file.containers["kanban"].version.as_deref(), Some("latest"));
        crate::lockfile::attach(&mut file).unwrap();
        assert_eq!(
            file.containers["kanban"]
                .resolved_package
                .as_ref()
                .map(|package| package.version.as_str()),
            Some("0.4.2")
        );
        assert!(
            downloads
                .iter()
                .all(|event| event.container.as_deref() == Some("kanban")),
            "{downloads:#?}"
        );
        assert_eq!(
            downloads.first().map(|event| (event.current, event.total)),
            Some((Some(0), Some(length)))
        );
        assert_eq!(
            downloads.last().map(|event| (event.current, event.total)),
            Some((Some(length), Some(length)))
        );
    }

    /// Runs `operation` until the compose file at `path` or its lock differs from before it, or
    /// until it ends; `false` when neither happens in 120s. `persist_mutation` writes both files
    /// without yielding, so once either is seen changed, both are written.
    async fn until_written(path: &Path, operation: impl std::future::Future) -> bool {
        let lock = crate::lockfile::lock_path(path);
        let read = || {
            (
                std::fs::read_to_string(path).ok(),
                std::fs::read_to_string(&lock).ok(),
            )
        };
        let before = read();
        // On the heap: an operation's future is too big for the test thread's stack.
        let operation = Box::pin(operation);
        let landed = async {
            while read() == before {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            tokio::select! {
                _ = operation => {}
                () = landed => {}
            }
        })
        .await
        .is_ok()
    }

    /// Through the lock the real `compose::add`s write: an adapter asked for by
    /// name, before or after a VM generated it, outlives the last VM, whose
    /// removal would otherwise destroy its live sandboxes. One only a VM asked
    /// for goes with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_an_adapter_no_one_named_goes_with_the_last_vm() {
        let server = crate::sandbox::tests::adapter_registry(&adapter_archive()).await;
        let uri = server.uri();
        // Each operation is followed until its edit lands, then dropped: what it does next waits
        // on an engine that is not listening (an add takes 10 to 20s to give up, a remove 80s).
        // A fixed 10s timer cut a slow add before its edit under a loaded suite. The rows run at
        // once.
        futures::future::join_all(
            [
                (&["iii-sandbox", "./vm"][..], true),
                (&["./vm", "iii-sandbox"][..], true),
                (&["./vm"][..], false),
            ]
            .map(|(adds, kept)| {
                let uri = uri.clone();
                async move {
                    // An empty `containers:` is not a project, so one container that is no VM.
                    let (dir, path) = vm_project(
                        "containers:\n  api:\n    worker: path://./api\n    scripts: { run: exit 0 }\n",
                    );
                    std::fs::create_dir(dir.path().join("api")).unwrap();
                    let daemon = Daemon::start(
                        "ws://127.0.0.1:1/ws".to_string(),
                        format!("by-name-adapter-{}", uuid::Uuid::new_v4()),
                        None,
                        EnginePolicy::External,
                    );
                    for worker in adds {
                        let landed = until_written(
                            &path,
                            crate::registry::TEST_REGISTRY.scope(
                                uri.clone(),
                                daemon.add(Some(&path), &[worker.to_string()], "add".into()),
                            ),
                        )
                        .await;
                        assert!(landed, "{adds:?}: the add of {worker} wrote nothing");
                    }
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(text.contains("sandbox-libkrun:"), "{adds:?}: {text}");
                    assert!(text.contains("vm:"), "{adds:?}: {text}");

                    let landed = until_written(
                        &path,
                        crate::registry::TEST_REGISTRY.scope(
                            uri.clone(),
                            daemon.remove(Some(&path), &["vm".to_string()], "remove".into(), false),
                        ),
                    )
                    .await;
                    assert!(landed, "{adds:?}: the removal wrote nothing");
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(!text.contains("vm:"), "{adds:?}: {text}");
                    assert_eq!(text.contains("sandbox-libkrun:"), kept, "{adds:?}: {text}");
                    // The next removal reads this lock: the root must outlive this one.
                    assert_eq!(
                        crate::lockfile::graphs(&ComposeFile::load(&path).unwrap())
                            .unwrap()
                            .contains_key("sandbox-libkrun"),
                        kept,
                        "{adds:?}"
                    );
                    daemon.shutdown().await;
                }
            }),
        )
        .await;
    }

    /// An update that names a generated adapter, as a refusal of
    /// `sandbox::start` advises, asks for a version and not for the adapter.
    #[tokio::test]
    async fn an_update_by_name_leaves_a_generated_adapter_generated() {
        let server = crate::sandbox::tests::adapter_registry(&adapter_archive()).await;
        let bound = std::time::Duration::from_secs(10);
        // An empty `containers:` is not a project, so one container that is no VM.
        let (dir, path) = vm_project(
            "containers:\n  api:\n    worker: path://./api\n    scripts: { run: exit 0 }\n",
        );
        std::fs::create_dir(dir.path().join("api")).unwrap();
        let daemon = Daemon::start(
            "ws://127.0.0.1:1/ws".to_string(),
            format!("update-by-name-{}", uuid::Uuid::new_v4()),
            None,
            EnginePolicy::External,
        );
        // Each edit is on disk long before its start gives up on the engine that
        // is not listening.
        let registry = &crate::registry::TEST_REGISTRY;
        let _ = tokio::time::timeout(
            bound,
            registry.scope(
                server.uri(),
                daemon.add(Some(&path), &["./vm".to_string()], "add".into()),
            ),
        )
        .await;
        let _ = tokio::time::timeout(
            bound,
            registry.scope(
                server.uri(),
                daemon.update(
                    Some(&path),
                    &["sandbox-libkrun@latest".to_string()],
                    "update".into(),
                ),
            ),
        )
        .await;
        assert!(
            !crate::lockfile::graphs(&ComposeFile::load(&path).unwrap())
                .unwrap()
                .contains_key("sandbox-libkrun"),
            "the update made the adapter a root"
        );

        let _ = tokio::time::timeout(
            bound,
            registry.scope(
                server.uri(),
                daemon.remove(Some(&path), &["vm".to_string()], "remove".into(), false),
            ),
        )
        .await;
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sandbox-libkrun:"), "{text}");
        daemon.shutdown().await;
    }

    #[test]
    fn identical_shared_dependencies_are_declared_once() {
        let state = crate::edit::parse_worker("state@1.0.0").unwrap();
        let queue = crate::edit::parse_worker("queue@1.0.0").unwrap();

        let merged =
            coalesce_containers(vec![state.clone(), queue.clone(), state.clone()]).unwrap();

        assert_eq!(merged, vec![state, queue]);
    }

    #[test]
    fn conflicting_shared_dependencies_are_rejected_before_editing() {
        let first = crate::edit::parse_worker("state@1.0.0").unwrap();
        let second = crate::edit::parse_worker("state@2.0.0").unwrap();

        for expanded in [vec![first.clone(), second.clone()], vec![second, first]] {
            let error = coalesce_containers(expanded)
                .expect_err("two versions of one shared dependency must not be order-dependent");

            assert_eq!(error.code(), "INVALID_WORKER_SPEC");
            assert!(error.to_string().contains("state"), "{error}");
            assert!(error.to_string().contains("conflicting"), "{error}");
        }
    }
    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_the_source_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        std::fs::write(&path, "before\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        write_atomically(&path, "after\n").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "after\n");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_through_a_symlink_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("shared.yaml");
        let link = dir.path().join("worker-compose.yaml");
        std::fs::write(&target, "before\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_atomically(&link, "after\n").unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after\n");
    }

    #[tokio::test]
    async fn failed_lock_write_restores_the_previous_compose_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.yaml");
        let previous = "containers:\n  api:\n    worker: path://.\n";
        let edited = "namespace: changed\ncontainers:\n  api:\n    worker: path://.\n";
        std::fs::write(&path, previous).unwrap();

        let mut compose = crate::ComposeFile::parse(edited, &path).unwrap();
        let prepared = crate::lockfile::prepare_metadata(&mut compose, &BTreeSet::new())
            .await
            .unwrap();
        std::fs::create_dir(crate::lockfile::lock_path(&path)).unwrap();

        let error = persist_mutation(&path, previous, edited, &prepared)
            .expect_err("the lock path is a directory");

        assert_eq!(error.code(), "IO_ERROR");
        assert_eq!(std::fs::read_to_string(path).unwrap(), previous);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_staging_file_is_private_from_creation() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-compose.staging");

        let file = open_private_temp(&path).unwrap();

        let mode = file.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[cfg(test)]
mod mutation_outcome_tests {
    use super::*;
    use crate::{
        lifecycle::{ContainerResult, OpError},
        state::ChildStatus,
    };

    fn optional_mailer_failure(operation_id: &str) -> OpResult {
        OpResult {
            operation_id: operation_id.into(),
            status: OpStatus::Ok,
            changed: false,
            containers: vec![ContainerResult {
                container: "mailer".into(),
                state: ChildStatus::Failed,
                changed: false,
                error: Some(OpError {
                    code: "STARTUP_TIMEOUT".into(),
                    message: "container 'mailer' was not ready after 2s".into(),
                    cause: None,
                }),
            }],
            primary_error: None,
        }
    }

    fn ready_mailer(operation_id: &str) -> OpResult {
        OpResult {
            operation_id: operation_id.into(),
            status: OpStatus::Ok,
            changed: true,
            containers: vec![ContainerResult {
                container: "mailer".into(),
                state: ChildStatus::Ready,
                changed: true,
                error: None,
            }],
            primary_error: None,
        }
    }

    #[test]
    fn concise_outcome_omits_healthy_containers_and_log_tails() {
        let primary_error = OpError {
            code: "CHILD_EXITED_BEFORE_REGISTRATION".into(),
            message: "container 'tailscale' exited with 1 before it registered. It last said:\nretry secret output".into(),
            cause: None,
        };
        let result = OpResult {
            operation_id: "diagnostic-only".into(),
            status: OpStatus::Failed,
            changed: true,
            containers: vec![
                ContainerResult {
                    container: "queue".into(),
                    state: ChildStatus::Ready,
                    changed: false,
                    error: None,
                },
                ContainerResult {
                    container: "console".into(),
                    state: ChildStatus::Ready,
                    changed: true,
                    error: None,
                },
                ContainerResult {
                    container: "tailscale".into(),
                    state: ChildStatus::Failed,
                    changed: false,
                    error: Some(primary_error.clone()),
                },
            ],
            primary_error: Some(primary_error),
        };

        let outcome = MutationOutcome::from_operations(
            OpStatus::Failed,
            true,
            Some("tailscale"),
            None,
            Some("0.1.3-experimental".into()),
            std::iter::once(&result),
        );

        let encoded = serde_json::to_value(&outcome).unwrap();
        assert_eq!(encoded["status"], "failed");
        assert_eq!(encoded["worker"], "tailscale");
        assert_eq!(encoded["affected_workers"], serde_json::json!(["console"]));
        assert_eq!(encoded["error"]["code"], "CHILD_EXITED_BEFORE_REGISTRATION");
        assert_eq!(
            encoded["error"]["message"],
            "container 'tailscale' exited with 1 before it registered"
        );
        assert!(encoded.get("workers").is_none());
        let encoded = encoded.to_string();
        for internal in ["operation_id", "containers", "queue", "retry secret output"] {
            assert!(!encoded.contains(internal), "leaked {internal}: {encoded}");
        }
    }

    #[test]
    fn failed_outcome_prefers_primary_error_over_earlier_container_error() {
        let primary_error = OpError {
            code: "CHILD_EXITED_BEFORE_REGISTRATION".into(),
            message: "container 'api' exited with 9 before it registered".into(),
            cause: None,
        };

        let result = OpResult {
            operation_id: "mixed-failure".into(),
            status: OpStatus::Failed,
            changed: false,
            containers: vec![
                ContainerResult {
                    container: "mailer".into(),
                    state: ChildStatus::Failed,
                    changed: false,
                    error: Some(OpError {
                        code: "STARTUP_TIMEOUT".into(),
                        message: "container 'mailer' was not ready after 2s".into(),
                        cause: None,
                    }),
                },
                ContainerResult {
                    container: "api".into(),
                    state: ChildStatus::Failed,
                    changed: false,
                    error: Some(primary_error.clone()),
                },
            ],
            primary_error: Some(primary_error),
        };

        let outcome = MutationOutcome::from_operations(
            OpStatus::Failed,
            false,
            None,
            None,
            None,
            std::iter::once(&result),
        );
        let encoded = serde_json::to_value(&outcome).unwrap();
        assert_eq!(
            encoded["error"]["code"], "CHILD_EXITED_BEFORE_REGISTRATION",
            "{encoded}"
        );
    }

    #[test]
    fn successful_outcome_reports_each_not_required_failure_once() {
        let restart = optional_mailer_failure("restart");
        let up = optional_mailer_failure("up");

        let outcome = MutationOutcome::from_operations(
            OpStatus::Ok,
            false,
            None,
            None,
            None,
            [&restart, &up].into_iter(),
        );

        assert_eq!(
            (outcome.error, outcome.not_required_failures),
            (None, Some(vec!["mailer".to_string()]))
        );
    }

    #[test]
    fn successful_outcome_omits_a_failure_recovered_by_a_later_operation() {
        let restart = optional_mailer_failure("restart");
        let up = ready_mailer("up");

        let outcome = MutationOutcome::from_operations(
            OpStatus::Ok,
            true,
            None,
            None,
            None,
            [&restart, &up].into_iter(),
        );

        assert_eq!((outcome.error, outcome.not_required_failures), (None, None));
    }
}

#[cfg(test)]
mod declared_dependency_tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::keep_declared_dependencies;
    use crate::edit::{NewContainer, Source};

    fn resolved(name: &str, version: &str) -> NewContainer {
        NewContainer {
            key: name.to_string(),
            source: Source::Package {
                reference: format!("api.workers.iii.dev/{name}"),
                version: Some(version.to_string()),
            },
            start_after: Vec::new(),
            fields: serde_yaml::Mapping::new(),
        }
    }

    #[test]
    fn an_add_leaves_already_declared_dependencies_alone() {
        let declared = crate::ComposeFile::parse(
            "namespace: default\ncontainers:\n  state:\n    worker: package://state\n    version: \"0.22.8\"\n  http:\n    worker: package://http\n    version: \"0.21.9\"\n",
            "/tmp/worker-compose.yaml",
        )
        .unwrap();
        let asked: BTreeSet<String> = ["provider-openai-codex".to_string()].into();
        let wanted = vec![
            resolved("state", "0.22.9"),
            resolved("llm-router", "1.4.19"),
            resolved("provider-openai-codex", "0.4.9"),
        ];
        let mut selected_versions = BTreeMap::from([
            ("state".to_string(), "0.22.9".to_string()),
            ("llm-router".to_string(), "1.4.19".to_string()),
            ("provider-openai-codex".to_string(), "0.4.9".to_string()),
        ]);

        let kept = keep_declared_dependencies(wanted, &asked, &declared, &mut selected_versions);
        let keys: Vec<&str> = kept.iter().map(|worker| worker.key.as_str()).collect();

        assert_eq!(keys, vec!["llm-router", "provider-openai-codex"]);
        assert_eq!(
            selected_versions
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["llm-router", "provider-openai-codex"],
            "the lock must not be forced to the dropped dependency version"
        );
    }

    #[test]
    fn an_explicitly_asked_worker_is_always_written_even_when_declared() {
        let declared = crate::ComposeFile::parse(
            "namespace: default\ncontainers:\n  state:\n    worker: package://state\n    version: \"0.22.8\"\n",
            "/tmp/worker-compose.yaml",
        )
        .unwrap();
        let asked: BTreeSet<String> = ["state".to_string()].into();
        let mut selected_versions = BTreeMap::from([("state".to_string(), "0.22.9".to_string())]);

        let kept = keep_declared_dependencies(
            vec![resolved("state", "0.22.9")],
            &asked,
            &declared,
            &mut selected_versions,
        );

        assert_eq!(
            kept.len(),
            1,
            "compose::add worker=state is the operator moving the pin on purpose"
        );
        assert_eq!(
            selected_versions.get("state").map(String::as_str),
            Some("0.22.9")
        );
    }
}

#[cfg(all(test, unix))]
pub(crate) mod findings_lifecycle_tests {
    use crate::sandbox::tests::{adapter_registry, manifest};
    use std::path::{Path, PathBuf};
    const VM_MANIFEST: &str = "runtime: {base_image: python}\nscripts: {start: run}\n";
    fn compose_path(dir: &Path, text: &str) -> PathBuf {
        let path = dir.join("worker-compose.yaml");
        std::fs::write(&path, text).unwrap();
        path
    }

    struct DaemonCleanup(Option<std::sync::Arc<crate::daemon::Daemon>>);
    impl Drop for DaemonCleanup {
        fn drop(&mut self) {
            let Some(daemon) = self.0.take() else {
                return;
            };
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async move {
                        daemon.shutdown().await;
                    });
            })
            .join()
            .unwrap();
        }
    }

    // Only PID files written by this fixture are eligible for cleanup. Production owns reaping.
    pub(crate) struct ProcessCleanup(pub(crate) Vec<PathBuf>);
    impl Drop for ProcessCleanup {
        fn drop(&mut self) {
            let owned: Vec<_> = self
                .0
                .iter()
                .flat_map(|path| {
                    std::fs::read_to_string(path)
                        .unwrap_or_default()
                        .lines()
                        .filter_map(|line| line.trim().parse::<u32>().ok())
                        .collect::<Vec<_>>()
                })
                .map(|pid| (pid, crate::process::birth_identity(pid)))
                .collect();
            for (pid, birth) in &owned {
                if crate::process::unix::is_same_process(*pid, birth)
                    && nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(*pid as i32)))
                        .is_ok_and(|group| group.as_raw() == *pid as i32)
                {
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(*pid as i32),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                }
            }
            // The supervised spawn's waiter must reap, even on a RED assertion/panic.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while owned
                .iter()
                .any(|(pid, birth)| crate::process::unix::is_same_process(*pid, birth))
            {
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            for (pid, birth) in owned {
                let reaped = !crate::process::unix::is_same_process(pid, &birth);
                eprintln!("fixture-owned pid {pid}: reaped={reaped}");
                if !std::thread::panicking() {
                    assert!(reaped, "fixture process {pid} was not reaped");
                }
            }
        }
    }
    /// A daemon with no engine, serving a long host build of `api` and an idle `web`.
    /// Returns once `api`'s build runs, with the task that awaits it.
    async fn daemon_with_a_running_build(
        dir: &Path,
    ) -> (
        std::sync::Arc<crate::daemon::Daemon>,
        PathBuf,
        tokio::task::JoinHandle<crate::error::Result<crate::lifecycle::BuildRun>>,
    ) {
        daemon_with_a_running_build_on(dir, "ws://127.0.0.1:1/ws".into()).await
    }

    async fn daemon_with_a_running_build_on(
        dir: &Path,
        engine_url: String,
    ) -> (
        std::sync::Arc<crate::daemon::Daemon>,
        PathBuf,
        tokio::task::JoinHandle<crate::error::Result<crate::lifecycle::BuildRun>>,
    ) {
        daemon_with_a_running_build_declared(dir, engine_url, false).await
    }

    async fn daemon_with_a_running_build_declared(
        dir: &Path,
        engine_url: String,
        dependency: bool,
    ) -> (
        std::sync::Arc<crate::daemon::Daemon>,
        PathBuf,
        tokio::task::JoinHandle<crate::error::Result<crate::lifecycle::BuildRun>>,
    ) {
        manifest(dir, "api", "scripts: {start: run}\n");
        manifest(dir, "web", "scripts: {start: run}\n");
        let marker = dir.join("build-started");
        let path = compose_path(
            dir,
            &format!(
                "containers:\n  api:\n    worker: path://./api\n    scripts: {{build: 'echo $$$$ > {}; exec sleep 60', run: echo ready}}\n  web:\n    worker: path://./web\n    scripts: {{run: echo ready}}\n",
                marker.display()
            ),
        );
        if dependency {
            let text = std::fs::read_to_string(&path).unwrap().replace(
                "worker: path://./api",
                "worker: path://./api\n    start_after: [web]",
            );
            std::fs::write(&path, text).unwrap();
        }
        let daemon = crate::daemon::Daemon::start(
            engine_url,
            format!("repro-{}", uuid::Uuid::new_v4()),
            None,
            crate::daemon::EnginePolicy::External,
        );
        let build = tokio::spawn({
            let daemon = std::sync::Arc::clone(&daemon);
            let path = path.clone();
            async move {
                daemon
                    .build(Some(&path), Some("api"), "build-op".into())
                    .await
            }
        });
        let mut setup_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the build never started"
            );
            assert!(
                !build.is_finished(),
                "the build ended early: {:?}",
                build.await
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        setup_cleanup.0.take();
        (daemon, path, build)
    }

    /// What became of the build: `None` while it still runs.
    async fn build_outcome(
        build: &mut tokio::task::JoinHandle<crate::error::Result<crate::lifecycle::BuildRun>>,
    ) -> Option<String> {
        match tokio::time::timeout(std::time::Duration::from_secs(2), build).await {
            Err(_) => None,
            Ok(joined) => Some(format!("{:?}", joined.unwrap())),
        }
    }

    /// Finding 7: a remove that fails validation must not stop the build of a worker it names.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn f07_a_refused_remove_leaves_the_build_running() {
        let dir = tempfile::tempdir().unwrap();
        let _cleanup = ProcessCleanup(vec![dir.path().join("build-started")]);
        let (daemon, path, mut build) = daemon_with_a_running_build(dir.path()).await;
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));

        let removed = daemon
            .remove(
                Some(&path),
                &["api".to_string(), "typo".to_string()],
                "remove-op".into(),
                false,
            )
            .await;
        let code = removed.as_ref().err().map(crate::error::ComposeError::code);
        let outcome = build_outcome(&mut build).await;

        let _ = daemon.down(Some(&path), None, "cleanup".into()).await;
        daemon.shutdown().await;
        assert_eq!(code, Some("UNKNOWN_CONTAINER"));
        assert!(
            outcome.is_none(),
            "remove failed with {code:?}, but the build of api had ended: {}",
            outcome.unwrap()
        );
    }

    /// Finding 8: `compose::down worker=web` must not cancel the build of `api`.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn f08_down_of_one_container_leaves_other_builds_running() {
        let dir = tempfile::tempdir().unwrap();
        let _cleanup = ProcessCleanup(vec![dir.path().join("build-started")]);
        let (daemon, path, mut build) = daemon_with_a_running_build(dir.path()).await;
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));

        let down = daemon
            .down(Some(&path), Some("web"), "down-op".into())
            .await;
        let outcome = build_outcome(&mut build).await;

        let _ = daemon.down(Some(&path), None, "cleanup".into()).await;
        if outcome.is_none() {
            let ended = tokio::time::timeout(std::time::Duration::from_secs(5), build)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(
                ended.cancelled,
                "whole-project down must still cancel every build"
            );
        }
        daemon.shutdown().await;
        assert!(down.is_ok(), "{down:?}");
        assert!(
            outcome.is_none(),
            "down of web ended the build of api: {}",
            outcome.unwrap()
        );
    }

    /// A tar.gz holding `files`: name, mode, body.
    fn tar_gz(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut archive = tar::Builder::new(encoder);
        for (name, mode, body) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(*mode);
            header.set_cksum();
            archive.append_data(&mut header, name, *body).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap()
    }

    /// Finding 2: `compose::build` updates a running generated 0.3.x adapter (spec 7.2) and restarts
    /// it during preparation. Cancellation must drain the replacement waiting for registration.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn f02_a_cancelled_build_leaves_no_untracked_adapter() {
        use sha2::Digest;
        use wiremock::{Mock, ResponseTemplate, matchers};

        use crate::sandbox::tests::{answered, fake_engine_url, not_found};

        let dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let pids = |version: &str| dir.path().join(format!("adapter-{version}.pids"));
        let _cleanup = ProcessCleanup(vec![pids("0.3.1"), pids("0.5.0")]);
        let live = |file: &Path| -> Vec<u32> {
            std::fs::read_to_string(file)
                .unwrap_or_default()
                .lines()
                .filter_map(|pid| pid.trim().parse().ok())
                .filter(|pid| crate::process::is_running(*pid))
                .collect()
        };
        // An adapter release: it notes its pid, then waits.
        let release = |version: &str| {
            tar_gz(&[(
                "worker",
                0o755,
                format!(
                    "#!/bin/sh\necho $$ >> {}\nexec sleep 60\n",
                    pids(version).display()
                )
                .as_bytes(),
            )])
        };
        let (old, new) = (release("0.3.1"), release("0.5.0"));
        let server = adapter_registry(&new).await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/artifact-031"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(old.clone()))
            .mount(&server)
            .await;

        // A 0.26 project: the generated adapter at 0.3.1, locked, and nothing in a VM yet.
        manifest(dir.path(), "link", VM_MANIFEST);
        let request = crate::edit::parse_worker("sandbox-libkrun@0.3.1").unwrap();
        let crate::edit::Outcome::Added(text) = crate::edit::upsert_container(
            "namespace: shop\nstartup_timeout: 20s\nstop_timeout: 1s\ncontainers: {}\n",
            &request,
        )
        .unwrap() else {
            panic!("the adapter is new");
        };
        let path = compose_path(dir.path(), &text);
        std::fs::write(
        crate::lockfile::lock_path(&path),
        format!(
            "version: 1\ncontainers:\n  sandbox-libkrun:\n    worker: package://api.workers.iii.dev/sandbox-libkrun\n    requested: \"0.3.1\"\n    resolved:\n      name: sandbox-libkrun\n      version: 0.3.1\n      type: binary\n      artifacts:\n        {target}:\n          url: {uri}/artifact-031\n          sha256: \"{sha}\"\n",
            target = crate::registry::host_targets()[0],
            uri = server.uri(),
            sha = hex::encode(sha2::Sha256::digest(&old)),
        ),
    )
    .unwrap();

        // The engine sees the 0.3.1 adapter; the 0.5.0 one never registers in time.
        let old_pids = pids("0.3.1");
        let (url, _called) = fake_engine_url(move |function, _| match function {
            "engine::workers::list" => {
                let workers: Vec<serde_json::Value> = (!live(&old_pids).is_empty())
                    .then(|| serde_json::json!({ "name": "sandbox-libkrun", "namespace": "shop" }))
                    .into_iter()
                    .collect();
                answered(serde_json::json!({ "workers": workers }))
            }
            "engine::functions::list" => answered(serde_json::json!({ "functions": [] })),
            "configuration::get" => {
                serde_json::json!({ "error": { "code": "NOT_FOUND", "message": "none" } })
            }
            "configuration::migration-capabilities" => {
                answered(serde_json::json!({ "source_priority_archive_revision": 1 }))
            }
            "configuration::migrate" => answered(serde_json::json!({ "action": "missing" })),
            _ => not_found(),
        })
        .await;
        let daemon = crate::daemon::Daemon::start(
            url,
            format!("repro-f02-{}", uuid::Uuid::new_v4()),
            None,
            crate::daemon::EnginePolicy::External,
        );
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        async fn scoped<T>(
            cache: PathBuf,
            registry: String,
            work: impl std::future::Future<Output = T>,
        ) -> T {
            crate::state::TEST_PACKAGE_CACHE
                .scope(cache, crate::registry::TEST_REGISTRY.scope(registry, work))
                .await
        }

        let up = scoped(
            cache.path().to_path_buf(),
            server.uri(),
            daemon.up(Some(&path), None, "up".into()),
        )
        .await
        .unwrap();
        assert_eq!(up.status, crate::lifecycle::OpStatus::Ok, "{up:?}");
        assert_eq!(live(&pids("0.3.1")).len(), 1, "the 0.3.1 adapter runs");

        // A VM container appears: the next preparation migrates and updates the adapter.
        std::fs::write(&path, format!("{text}  link:\n    worker: path://./link\n")).unwrap();
        let build = tokio::spawn({
            let (daemon, path, cache, registry) = (
                std::sync::Arc::clone(&daemon),
                path.clone(),
                cache.path().to_path_buf(),
                server.uri(),
            );
            async move {
                scoped(
                    cache,
                    registry,
                    daemon.build(Some(&path), Some("link"), "build-op".into()),
                )
                .await
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while live(&pids("0.5.0")).is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the 0.5.0 adapter never started"
            );
            assert!(
                !build.is_finished(),
                "the build ended early: {:?}",
                build.await
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // `compose::down worker=link` cancels the build (spec 7.4) while the adapter starts.
        let down = daemon
            .down(Some(&path), Some("link"), "down-op".into())
            .await;
        let built = tokio::time::timeout(std::time::Duration::from_secs(10), build)
            .await
            .expect("the build ended")
            .unwrap();
        let project = daemon.status(Some(&path)).await.unwrap();
        let adapter = project
            .status()
            .await
            .unwrap()
            .into_iter()
            .find(|status| status.container == "sandbox-libkrun")
            .unwrap();
        let after_cancel = live(&pids("0.5.0"));
        // A whole-project down stops what the project knows of.
        let _ = daemon.down(Some(&path), None, "down-all".into()).await;
        let after_down = live(&pids("0.5.0"));
        daemon.shutdown().await;

        assert!(down.is_ok(), "{down:?}");
        assert!(
            after_cancel.is_empty() && after_down.is_empty(),
            "the build ended with {built:?}\nthe project shows the adapter as {:?} (pid {:?})\n0.5.0 \
         adapter processes alive after the cancel: {after_cancel:?}, and still alive after a \
         whole-project down: {after_down:?}",
            adapter.state,
            adapter.pid,
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f07_invalid_dependency_graph_leaves_the_build_running() {
        let dir = tempfile::tempdir().unwrap();
        let _cleanup = ProcessCleanup(vec![dir.path().join("build-started")]);
        let (daemon, path, mut build) = daemon_with_a_running_build(dir.path()).await;
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        let text = std::fs::read_to_string(&path).unwrap().replace(
            "worker: path://./web",
            "worker: path://./web\n    start_after: [typo]",
        );
        std::fs::write(&path, &text).unwrap();
        let removed = daemon
            .remove(Some(&path), &["api".into()], "bad-graph".into(), false)
            .await;
        let outcome = build_outcome(&mut build).await;
        // Restore only this fixture so teardown can load the declaration again.
        std::fs::write(&path, text.replace("    start_after: [typo]\n", "")).unwrap();
        assert_eq!(removed.unwrap_err().code(), "UNKNOWN_DEPENDENCY");
        assert!(
            outcome.is_none(),
            "invalid graph stopped build: {outcome:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_down_of_the_building_container_cancels_and_drains_it() {
        let dir = tempfile::tempdir().unwrap();
        let _cleanup = ProcessCleanup(vec![dir.path().join("build-started")]);
        let (daemon, path, build) = daemon_with_a_running_build(dir.path()).await;
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        let down = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            daemon.down(Some(&path), Some("api"), "down-api".into()),
        )
        .await
        .unwrap()
        .unwrap();
        let outcome = build.await.unwrap().unwrap();
        assert_eq!(down.status, crate::lifecycle::OpStatus::Ok);
        assert!(outcome.cancelled, "{outcome:?}");
        let pid: u32 = std::fs::read_to_string(dir.path().join("build-started"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            !crate::process::is_running(pid),
            "down returned before the build was reaped"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_down_of_a_dependency_cancels_affected_builds_only() {
        let dir = tempfile::tempdir().unwrap();
        let _cleanup = ProcessCleanup(vec![dir.path().join("build-started")]);
        let (daemon, path, build) =
            daemon_with_a_running_build_declared(dir.path(), "ws://127.0.0.1:1/ws".into(), true)
                .await;
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            daemon.down(Some(&path), Some("web"), "down-dependency".into()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(build.await.unwrap().unwrap().cancelled);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_queued_builds_are_cancelled_by_scope_and_the_gate_lives_through_down() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "api", "scripts: {start: run}\n");
        manifest(dir.path(), "web", "scripts: {start: run}\n");
        let path = compose_path(
            dir.path(),
            "containers:\n  api: {worker: path://./api, scripts: {build: echo built, run: echo ready}}\n  web: {worker: path://./web, scripts: {build: echo built, run: echo ready}}\n",
        );
        let daemon = crate::daemon::Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            uuid::Uuid::new_v4().to_string(),
            None,
            crate::daemon::EnginePolicy::External,
        );
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        let mutation = daemon.lock_mutation(&path, "compose::add", "test").await;
        let mut api = Box::pin(daemon.build(Some(&path), Some("api"), "queued-api".into()));
        let mut web = Box::pin(daemon.build(Some(&path), Some("web"), "queued-web".into()));
        assert!(futures::poll!(api.as_mut()).is_pending());
        assert!(futures::poll!(web.as_mut()).is_pending());
        let mut down = Box::pin(daemon.down(Some(&path), Some("api"), "down".into()));
        assert!(futures::poll!(down.as_mut()).is_pending());
        assert_eq!(api.await.unwrap_err().code(), "OPERATION_CANCELLED");
        assert!(
            futures::poll!(web.as_mut()).is_pending(),
            "unrelated queued build cancelled"
        );
        assert!(futures::poll!(down.as_mut()).is_pending());
        // Admission stays closed while down is waiting for mutation.
        assert_eq!(
            daemon
                .build(Some(&path), Some("api"), "late-api".into())
                .await
                .unwrap_err()
                .code(),
            "OPERATION_CANCELLED"
        );
        drop(mutation);
        let (web, down) = tokio::join!(web, down);
        assert!(!web.unwrap().cancelled);
        assert_eq!(down.unwrap().status, crate::lifecycle::OpStatus::Ok);
    }

    /// A worker stopped alone leaves what starts after it running, and building.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn down_alone_does_not_cancel_the_builds_of_what_starts_after_it() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "api", "scripts: {start: run}\n");
        manifest(dir.path(), "web", "scripts: {start: run}\n");
        let path = compose_path(
            dir.path(),
            "containers:\n  api: {worker: path://./api, scripts: {build: echo built, run: echo ready}}\n  web: {worker: path://./web, start_after: [api], scripts: {build: echo built, run: echo ready}}\n",
        );
        let daemon = crate::daemon::Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            uuid::Uuid::new_v4().to_string(),
            None,
            crate::daemon::EnginePolicy::External,
        );
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        let mutation = daemon.lock_mutation(&path, "compose::add", "test").await;
        let mut web = Box::pin(daemon.build(Some(&path), Some("web"), "queued-web".into()));
        assert!(futures::poll!(web.as_mut()).is_pending());
        let mut down = Box::pin(daemon.down_alone(Some(&path), "api", "down".into()));
        assert!(futures::poll!(down.as_mut()).is_pending());
        assert!(
            futures::poll!(web.as_mut()).is_pending(),
            "the build of a dependent was cancelled"
        );
        drop(mutation);
        let (web, down) = tokio::join!(web, down);
        assert!(!web.unwrap().cancelled);
        assert_eq!(down.unwrap().status, crate::lifecycle::OpStatus::Ok);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f07_a_valid_remove_drains_builds_without_deadlocking() {
        use crate::sandbox::tests::{answered, fake_engine_url, not_found};
        let (url, _) = fake_engine_url(|function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({"workers": []})),
            "engine::functions::list" => answered(serde_json::json!({"functions": []})),
            "configuration::get" => {
                serde_json::json!({"error": {"code": "NOT_FOUND", "message": "none"}})
            }
            "configuration::migration-capabilities" => {
                answered(serde_json::json!({"source_priority_archive_revision": 1}))
            }
            "configuration::migrate" => answered(serde_json::json!({"action": "missing"})),
            _ => not_found(),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let _cleanup = ProcessCleanup(vec![dir.path().join("build-started")]);
        let (daemon, path, build) = daemon_with_a_running_build_on(dir.path(), url).await;
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        // The survivor's echo exits before registering; its failure is unrelated to removal.
        let removed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            daemon.remove(Some(&path), &["api".into()], "remove".into(), false),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(removed.changed);
        assert!(build.await.unwrap().unwrap().cancelled);
        let current = crate::ComposeFile::load(&path).unwrap();
        assert!(!current.containers.contains_key("api"));
        assert!(current.containers.contains_key("web"));
        assert!(
            !crate::build_step::slot(&path, "api").await.stopping(),
            "remove leaked its stopping guard"
        );
    }

    #[tokio::test]
    async fn f08_build_scope_includes_migrating_adapter_and_its_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "vm", VM_MANIFEST);
        manifest(dir.path(), "host", "scripts: {start: run}\n");
        let path = compose_path(
            dir.path(),
            "containers:\n  host: {worker: path://./host}\n  sb: {worker: package://sandbox-libkrun, version: 0.3.1, start_after: [host]}\n  vm: {worker: path://./vm}\n",
        );
        let file = crate::ComposeFile::load(&path).unwrap();
        assert_eq!(
            super::build_scope(&file, Some("vm")).unwrap(),
            std::collections::BTreeSet::from(["host".into(), "sb".into(), "vm".into()])
        );
    }

    /// A 0.26 VM that does not list its adapter in `start_after` is still removed before it: the
    /// adapter goes last.
    #[test]
    fn a_legacy_vm_is_removed_before_its_adapter_without_an_edge() {
        let dir = tempfile::tempdir().unwrap();
        manifest(
            dir.path(),
            "sb",
            "name: sandbox-libkrun\nscripts: {start: run}\n",
        );
        manifest(
            dir.path(),
            "vm",
            "runtime: {base_image: python}\nscripts: {start: run}\n",
        );
        for key in ["host", "web"] {
            manifest(dir.path(), key, "scripts: {start: run}\n");
        }
        let path = compose_path(
            dir.path(),
            "containers:\n  vm: {worker: path://./vm}\n  host: {worker: path://./host}\n  sb: {worker: path://./sb, start_after: [host]}\n  web: {worker: path://./web}\n",
        );
        let file = crate::ComposeFile::load(&path).unwrap();
        let order = super::removal_order(
            &file,
            &std::collections::BTreeSet::from(["vm", "host", "sb", "web"]),
        )
        .unwrap();
        let at =
            |order: &[String], key: &str| order.iter().position(|worker| worker == key).unwrap();
        // The VM before its adapter, and the adapter before what it starts after.
        assert!(at(&order, "vm") < at(&order, "sb"), "{order:?}");
        assert!(at(&order, "sb") < at(&order, "host"), "{order:?}");
        assert_eq!(order.len(), 4, "{order:?}");
        // The same when the adapter goes because its last VM does.
        let order = super::removal_order_with(
            &file,
            &std::collections::BTreeSet::from(["vm", "host"]),
            "sb",
        )
        .unwrap();
        assert!(at(&order, "vm") < at(&order, "sb"), "{order:?}");
        assert!(at(&order, "sb") < at(&order, "host"), "{order:?}");
        assert_eq!(order.len(), 3, "{order:?}");
    }

    /// A failed rebuild of an update is finished by retrying it, which restarts the container on
    /// the version the file and the lock name; a restart by hand would keep the held, previous
    /// one.
    #[test]
    fn a_failed_rebuild_is_finished_by_retrying_the_update() {
        for cascaded in [false, true] {
            let retry = super::rebuild_retry("update", cascaded);
            assert!(retry.contains("retry the update"), "{retry}");
            assert!(!retry.contains("compose::restart"), "{retry}");
            assert!(!retry.contains("compose::build"), "{retry}");
        }
    }

    async fn assert_down_uses_loaded_build_plan(remove_build_declaration: bool) {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("build-started");
        let _cleanup = ProcessCleanup(vec![marker.clone()]);
        for key in ["api", "web"] {
            manifest(dir.path(), key, "scripts: {start: run}\n");
        }
        let original = format!(
            "containers:\n  api:\n    worker: path://./api\n    start_after: [web]\n    scripts:\n      build: 'echo $$$$ > {}; exec sleep 60'\n      run: echo ready\n  web: {{worker: path://./web, scripts: {{run: echo ready}}}}\n",
            marker.display()
        );
        let path = compose_path(dir.path(), &original);
        let daemon = crate::daemon::Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            uuid::Uuid::new_v4().to_string(),
            None,
            crate::daemon::EnginePolicy::External,
        );
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        daemon.project(&path).await.unwrap();
        let edited = if remove_build_declaration {
            original
                .lines()
                .filter(|line| !line.contains("      build:"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n"
        } else {
            original.replace("    start_after: [web]\n", "")
        };
        std::fs::write(&path, edited).unwrap();
        let mut build = tokio::spawn({
            let daemon = std::sync::Arc::clone(&daemon);
            let path = path.clone();
            async move {
                daemon
                    .build(
                        Some(&path),
                        if remove_build_declaration {
                            None
                        } else {
                            Some("api")
                        },
                        "stale-build".into(),
                    )
                    .await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !marker.exists() {
                assert!(!build.is_finished(), "loaded build did not run");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let target = if remove_build_declaration {
            "api"
        } else {
            "web"
        };
        let down = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            daemon.down(Some(&path), Some(target), "stale-down".into()),
        )
        .await
        .unwrap()
        .unwrap();
        let pid: u32 = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let reaped = !crate::process::is_running(pid);
        // The gate drains ownership before Tokio publishes JoinHandle completion.
        let completed =
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut build).await;
        let ended = completed.is_ok();
        daemon
            .down(Some(&path), None, "cleanup".into())
            .await
            .unwrap();
        let outcome = match completed {
            Ok(result) => result.unwrap().unwrap(),
            Err(_) => build.await.unwrap().unwrap(),
        };
        assert_eq!(down.status, crate::lifecycle::OpStatus::Ok);
        assert!(
            ended && reaped,
            "selective down missed loaded plan: remove_build_declaration={remove_build_declaration}, ended={ended}, reaped={reaped}"
        );
        assert!(outcome.cancelled);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_r1_down_uses_loaded_dependencies_after_disk_edit() {
        assert_down_uses_loaded_build_plan(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_r1_down_cancels_loaded_targets_removed_from_disk_build_scripts() {
        assert_down_uses_loaded_build_plan(true).await;
    }

    async fn assert_down_ignores_invalid_disk(kind: &str, target: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("build-started");
        let _cleanup = ProcessCleanup(vec![marker.clone()]);
        let (daemon, path, mut build) = daemon_with_a_running_build(dir.path()).await;
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        let original = std::fs::read_to_string(&path).unwrap();
        let lock = crate::lockfile::lock_path(&path);
        let original_lock = std::fs::read(&lock).unwrap();
        match kind {
            "graph" => std::fs::write(
                &path,
                original.replace(
                    "worker: path://./api",
                    "worker: path://./api\n    start_after: [typo]",
                ),
            )
            .unwrap(),
            "yaml" => std::fs::write(&path, "containers: [broken\n").unwrap(),
            "lock" => std::fs::write(&lock, "containers: [broken\n").unwrap(),
            _ => unreachable!(),
        }
        let down = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            daemon.down(Some(&path), target, "invalid-disk-down".into()),
        )
        .await
        .unwrap();
        let pid: u32 = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let reaped = !crate::process::is_running(pid);
        // The gate drains ownership before Tokio publishes JoinHandle completion.
        let completed =
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut build).await;
        let ended = completed.is_ok();
        // RED cleanup must work without relying on the broken path under test.
        std::fs::write(&path, original).unwrap();
        std::fs::write(&lock, original_lock).unwrap();
        daemon
            .down(Some(&path), None, "cleanup".into())
            .await
            .unwrap();
        let outcome = match completed {
            Ok(result) => result.unwrap().unwrap(),
            Err(_) => build.await.unwrap().unwrap(),
        };
        assert!(down.is_ok(), "loaded down refused {kind}: {down:?}");
        assert!(
            ended && reaped,
            "loaded down did not drain on invalid {kind}: ended={ended}, reaped={reaped}"
        );
        assert!(outcome.cancelled);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_r2_whole_down_ignores_invalid_disk_dependency_graph() {
        assert_down_ignores_invalid_disk("graph", None).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_r2_whole_down_ignores_invalid_disk_yaml() {
        assert_down_ignores_invalid_disk("yaml", None).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_r2_whole_down_ignores_malformed_disk_lock() {
        assert_down_ignores_invalid_disk("lock", None).await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_r2_selective_down_ignores_invalid_disk_yaml() {
        assert_down_ignores_invalid_disk("yaml", Some("api")).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_r2_disk_edit_while_down_waits_for_mutation_cannot_abort_teardown() {
        let dir = tempfile::tempdir().unwrap();
        let _cleanup = ProcessCleanup(vec![dir.path().join("build-started")]);
        let (daemon, path, build) = daemon_with_a_running_build(dir.path()).await;
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        let mutation = daemon.lock_mutation(&path, "compose::add", "test").await;
        let mut down = Box::pin(daemon.down(Some(&path), None, "waiting-down".into()));
        assert!(futures::poll!(down.as_mut()).is_pending());
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), build)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .cancelled
        );
        assert!(futures::poll!(down.as_mut()).is_pending());
        std::fs::write(&path, "containers: [broken\n").unwrap();
        drop(mutation);
        let down = tokio::time::timeout(std::time::Duration::from_secs(5), down)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(down.status, crate::lifecycle::OpStatus::Ok);
        assert!(
            down.containers
                .iter()
                .all(|result| result.state == crate::state::ChildStatus::Stopped)
        );
    }

    #[tokio::test]
    async fn f08_r1_widening_a_registered_scope_observes_an_active_stop() {
        let gate = std::sync::Arc::new(super::BuildGate::default());
        let (registered, cancel) =
            gate.register("widen", std::collections::BTreeSet::from(["api".into()]));
        let _stopping = gate
            .stop(Some(std::collections::BTreeSet::from(["web".into()])))
            .await;
        assert!(!cancel.requested());
        registered.set_scope(std::collections::BTreeSet::from([
            "api".into(),
            "web".into(),
        ]));
        assert!(
            cancel.requested(),
            "plan widening must latch cancellation before execution"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_r1_build_executes_the_registered_snapshot_after_reconciliation() {
        use crate::sandbox::tests::{answered, fake_engine_url, not_found};
        let (url, _) = fake_engine_url(|function, _| match function {
            "engine::workers::list" => answered(serde_json::json!({"workers": []})),
            "engine::functions::list" => answered(serde_json::json!({"functions": []})),
            "configuration::get" => {
                serde_json::json!({"error": {"code": "NOT_FOUND", "message": "none"}})
            }
            "configuration::migration-capabilities" => {
                answered(serde_json::json!({"source_priority_archive_revision": 1}))
            }
            "configuration::migrate" => answered(serde_json::json!({"action": "missing"})),
            _ => not_found(),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        for key in ["api", "web"] {
            manifest(dir.path(), key, "scripts: {start: run}\n");
        }
        let old_marker = dir.path().join("old-plan");
        let new_marker = dir.path().join("new-plan");
        let original = format!(
            "containers:\n  api:\n    worker: path://./api\n    start_after: [web]\n    scripts: {{build: 'echo old > {}', run: echo ready}}\n  web: {{worker: path://./web, scripts: {{run: echo ready}}}}\n",
            old_marker.display()
        );
        let path = compose_path(dir.path(), &original);
        let daemon = crate::daemon::Daemon::start(
            url,
            uuid::Uuid::new_v4().to_string(),
            None,
            crate::daemon::EnginePolicy::External,
        );
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        let project = daemon.project(&path).await.unwrap();
        let (plan, registered, signal) = {
            let _mutation = daemon.lock_mutation(&path, "compose::add", "test").await;
            let plan = project.build_plan(Some("api")).await.unwrap();
            let gate = daemon.build_gate(&path).await;
            let (registered, signal) = gate.register("snapshot", plan.scope());
            (plan, registered, signal)
        };
        {
            // Reconcile through the same mutation boundary production uses, not a private field write.
            let _mutation = daemon.lock_mutation(&path, "compose::add", "test").await;
            let edited = original.replace("    start_after: [web]\n", "").replace(
                &format!("echo old > {}", old_marker.display()),
                &format!("echo new > {}", new_marker.display()),
            );
            std::fs::write(&path, &edited).unwrap();
            let file = crate::ComposeFile::load(&path).unwrap();
            project
                .reconcile_file(file, &[], "new-declaration".into())
                .await;
        }
        assert_eq!(
            plan.scope(),
            std::collections::BTreeSet::from(["api".into(), "web".into()])
        );
        assert_eq!(
            project.build_plan(Some("api")).await.unwrap().scope(),
            std::collections::BTreeSet::from(["api".into()])
        );
        // Reconciliation ran the new build as part of starting the new declaration.
        // Reset only its marker so the next assertions isolate the old registered execution.
        assert!(new_marker.exists());
        std::fs::remove_file(&new_marker).unwrap();
        assert!(!old_marker.exists());
        let built = project
            .build_prepared(plan, "snapshot", &signal)
            .await
            .unwrap();
        drop(registered);
        assert!(!built.cancelled);
        assert!(
            old_marker.exists(),
            "execution silently took a newer Project snapshot"
        );
        assert!(
            !new_marker.exists(),
            "execution used the newer build command"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f08_r1_failed_preparation_releases_the_operation_registration() {
        let dir = tempfile::tempdir().unwrap();
        manifest(dir.path(), "api", "scripts: {start: run}\n");
        let path = compose_path(
            dir.path(),
            "containers:\n  api: {worker: path://./api, scripts: {build: echo built, run: echo ready}}\n",
        );
        let daemon = crate::daemon::Daemon::start(
            "ws://127.0.0.1:1/ws".into(),
            uuid::Uuid::new_v4().to_string(),
            None,
            crate::daemon::EnginePolicy::External,
        );
        let _daemon_cleanup = DaemonCleanup(Some(std::sync::Arc::clone(&daemon)));
        let mutation = daemon.lock_mutation(&path, "compose::add", "test").await;
        let mut build = Box::pin(daemon.build(Some(&path), Some("api"), "failed-prepare".into()));
        assert!(futures::poll!(build.as_mut()).is_pending());
        let gate = daemon.build_gate(&path).await;
        assert_eq!(gate.state.lock().unwrap().operations.len(), 1);
        // A legal operator file save invalidates only preparation, after admission.
        std::fs::write(&path, "containers: [broken\n").unwrap();
        drop(mutation);
        assert!(build.await.is_err());
        assert!(gate.state.lock().unwrap().operations.is_empty());
        let _stopping = gate.stop(None).await;
    }
}
